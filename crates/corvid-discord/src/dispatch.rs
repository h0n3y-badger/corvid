//! Gateway dispatches → Store mutations + Events. Pure (no I/O) so it can be
//! tested with synthetic fixtures.
// SPDX-License-Identifier: MIT

use crate::event::Event;
use crate::model::*;
use crate::store::{ChannelMessages, MAX_MESSAGES_PER_CHANNEL, MemberList, MemberListItem, Store};
use crate::util::{now_ms, parse_iso8601_ms};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) fn vid(v: &Value) -> Option<Id> {
    match v {
        Value::String(s) => s.parse().ok().map(Id),
        Value::Number(n) => n.as_u64().map(Id),
        _ => None,
    }
}

pub(crate) fn get_id(v: &Value, k: &str) -> Option<Id> {
    vid(v.get(k)?)
}

fn de<T: DeserializeOwned>(v: &Value) -> Option<T> {
    match T::deserialize(v) {
        Ok(t) => Some(t),
        Err(e) => {
            log::debug!("deserialize {}: {e}", std::any::type_name::<T>());
            None
        }
    }
}

fn arr<'a>(v: &'a Value, k: &str) -> impl Iterator<Item = &'a Value> + use<'a> {
    v.get(k).and_then(Value::as_array).map(|a| a.iter()).into_iter().flatten()
}

fn bool_of(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

#[derive(Debug, Clone)]
struct PendingVoiceServer {
    token: String,
    endpoint: String,
    server_id: Id,
}

pub(crate) struct Dispatcher {
    pub log_deletes: bool,
    /// Guild order of the last READY (READY_SUPPLEMENTAL arrays are parallel to it).
    pub ready_guilds: Vec<Id>,
    /// Channel the UI is looking at (no mention badge increments there).
    pub focused: Arc<Mutex<Option<Id>>>,
    pending_voice: Option<PendingVoiceServer>,
    /// MessageLogger persistence (None = in-memory only).
    pub hooks: Option<crate::msglog_hook::Hooks>,
    /// Recorded under the store lock, run by the gateway afterwards.
    pub(crate) log_ops: Vec<crate::msglog_hook::LogOp>,
}

impl Dispatcher {
    pub fn new(log_deletes: bool, focused: Arc<Mutex<Option<Id>>>) -> Self {
        Dispatcher { log_deletes, ready_guilds: Vec::new(), focused, pending_voice: None, hooks: None, log_ops: Vec::new() }
    }

    /// Apply one dispatch; returns the events to emit.
    pub fn apply(&mut self, s: &mut Store, t: &str, d: &Value) -> Vec<Event> {
        let mut ev = Vec::new();
        match t {
            "READY" => self.ready(s, d, &mut ev),
            "READY_SUPPLEMENTAL" => self.ready_supplemental(s, d, &mut ev),
            "RESUMED" => {}
            "GUILD_CREATE" => {
                if let Some(id) = guild_create(s, d) {
                    ev.push(Event::GuildChanged(id));
                }
            }
            "GUILD_UPDATE" => {
                if let Some(id) = guild_update(s, d) {
                    ev.push(Event::GuildChanged(id));
                }
            }
            "GUILD_DELETE" => {
                if let Some(id) = get_id(d, "id") {
                    if bool_of(d, "unavailable") {
                        if let Some(g) = s.guilds.get_mut(&id) {
                            g.unavailable = true;
                        }
                        ev.push(Event::GuildChanged(id));
                    } else {
                        remove_guild(s, id);
                        ev.push(Event::GuildRemoved(id));
                    }
                }
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
                if let Some(ch) = de::<Channel>(d) {
                    let id = ch.id;
                    insert_channel(s, ch, get_id(d, "guild_id"), d.get("recipients"));
                    ev.push(Event::ChannelChanged(id));
                }
            }
            "CHANNEL_DELETE" | "THREAD_DELETE" => {
                if let Some(id) = get_id(d, "id") {
                    remove_channel(s, id);
                    ev.push(Event::ChannelRemoved(id));
                }
            }
            "CHANNEL_RECIPIENT_ADD" | "CHANNEL_RECIPIENT_REMOVE" => {
                if let (Some(c), Some(u)) = (get_id(d, "channel_id"), d.get("user")) {
                    let uid = upsert_user(s, u);
                    if let (Some(ch), Some(uid)) = (s.channels.get_mut(&c), uid) {
                        ch.recipient_ids.retain(|r| *r != uid);
                        if t == "CHANNEL_RECIPIENT_ADD" {
                            ch.recipient_ids.push(uid);
                        }
                        ev.push(Event::ChannelChanged(c));
                    }
                }
            }
            "CHANNEL_PINS_UPDATE" => {
                if let Some(c) = get_id(d, "channel_id")
                    && let Some(ch) = s.channels.get_mut(&c)
                {
                    ch.last_pin_timestamp = d.get("last_pin_timestamp").and_then(Value::as_str).map(str::to_owned);
                    ev.push(Event::ChannelChanged(c));
                }
            }
            "THREAD_LIST_SYNC" => thread_list_sync(s, d, &mut ev),
            "THREAD_MEMBERS_UPDATE" => {
                if let Some(id) = get_id(d, "id")
                    && let Some(ch) = s.channels.get_mut(&id)
                {
                    if let Some(n) = d.get("member_count").and_then(Value::as_u64) {
                        ch.member_count = Some(n as u32);
                    }
                    ev.push(Event::ChannelChanged(id));
                }
            }
            "MESSAGE_CREATE" => self.message_create(s, d, &mut ev),
            "MESSAGE_UPDATE" => self.message_update(s, d, &mut ev),
            "MESSAGE_DELETE" => {
                if let (Some(c), Some(m)) = (get_id(d, "channel_id"), get_id(d, "id"))
                    && self.delete_message(s, c, m)
                {
                    ev.push(Event::MessagesChanged { channel: c });
                }
            }
            "MESSAGE_DELETE_BULK" => {
                if let Some(c) = get_id(d, "channel_id") {
                    let mut any = false;
                    for m in arr(d, "ids").filter_map(vid) {
                        any |= self.delete_message(s, c, m);
                    }
                    if any {
                        ev.push(Event::MessagesChanged { channel: c });
                    }
                }
            }
            "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" | "MESSAGE_REACTION_REMOVE_ALL" | "MESSAGE_REACTION_REMOVE_EMOJI" => {
                if let Some(c) = reaction(s, t, d) {
                    ev.push(Event::MessagesChanged { channel: c });
                }
            }
            "MESSAGE_ACK" => {
                if let (Some(c), Some(m)) = (get_id(d, "channel_id"), get_id(d, "message_id")) {
                    let rs = s.read_states.entry(c).or_default();
                    rs.last_message_id = Some(m);
                    rs.mention_count = d.get("mention_count").and_then(Value::as_u64).unwrap_or(0) as u32;
                    ev.push(Event::ReadStateChanged { channel: c });
                }
            }
            "CHANNEL_UNREAD_UPDATE" => {
                for u in arr(d, "channel_unread_updates") {
                    if let Some(c) = get_id(u, "id")
                        && let Some(ch) = s.channels.get_mut(&c)
                    {
                        if let Some(m) = get_id(u, "last_message_id") {
                            ch.last_message_id = ch.last_message_id.max(Some(m));
                        }
                        if let Some(p) = u.get("last_pin_timestamp").and_then(Value::as_str) {
                            ch.last_pin_timestamp = Some(p.to_owned());
                        }
                        ev.push(Event::ReadStateChanged { channel: c });
                    }
                }
            }
            "TYPING_START" => {
                if let (Some(c), Some(u)) = (get_id(d, "channel_id"), get_id(d, "user_id")) {
                    if let (Some(g), Some(m)) = (get_id(d, "guild_id"), d.get("member")) {
                        upsert_member(s, g, m, Some(u));
                    }
                    s.typing.entry(c).or_default().insert(u, now_ms());
                    ev.push(Event::TypingChanged { channel: c });
                }
            }
            "PRESENCE_UPDATE" => {
                if let Some(u) = d.get("user") {
                    let uid = if u.get("username").is_some() { upsert_user(s, u) } else { get_id(u, "id") };
                    if let Some(uid) = uid {
                        s.presences.insert(uid, presence_of(d));
                        if u.get("username").is_some() {
                            ev.push(Event::UserChanged { user: uid });
                        }
                        ev.push(Event::PresenceChanged { user: uid });
                    }
                }
            }
            "GUILD_MEMBER_ADD" | "GUILD_MEMBER_UPDATE" => {
                if let Some(g) = get_id(d, "guild_id")
                    && let Some(uid) = upsert_member(s, g, d, None)
                {
                    if uid == s.me.id {
                        // our roles changed: permissions / channel tree
                        ev.push(Event::GuildChanged(g));
                    }
                    ev.push(Event::MembersChanged { guild: g });
                }
            }
            "GUILD_MEMBER_REMOVE" => {
                if let (Some(g), Some(u)) = (get_id(d, "guild_id"), d.get("user").and_then(|u| get_id(u, "id"))) {
                    if let Some(m) = s.members.get_mut(&g) {
                        m.remove(&u);
                    }
                    ev.push(Event::MembersChanged { guild: g });
                }
            }
            "GUILD_MEMBERS_CHUNK" => {
                if let Some(g) = get_id(d, "guild_id") {
                    for m in arr(d, "members") {
                        upsert_member(s, g, m, None);
                    }
                    for p in arr(d, "presences") {
                        if let Some(u) = p.get("user").and_then(|u| get_id(u, "id")) {
                            s.presences.insert(u, presence_of(p));
                        }
                    }
                    ev.push(Event::MembersChanged { guild: g });
                }
            }
            "GUILD_MEMBER_LIST_UPDATE" => {
                if let Some(g) = member_list_update(s, d) {
                    ev.push(Event::MemberListChanged { guild: g });
                }
            }
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                if let (Some(g), Some(role)) = (get_id(d, "guild_id"), d.get("role").and_then(de::<Role>))
                    && let Some(guild) = s.guilds.get_mut(&g)
                {
                    match guild.roles.iter_mut().find(|r| r.id == role.id) {
                        Some(r) => *r = role,
                        None => guild.roles.push(role),
                    }
                    ev.push(Event::GuildChanged(g));
                }
            }
            "GUILD_ROLE_DELETE" => {
                if let (Some(g), Some(rid)) = (get_id(d, "guild_id"), get_id(d, "role_id"))
                    && let Some(guild) = s.guilds.get_mut(&g)
                {
                    guild.roles.retain(|r| r.id != rid);
                    ev.push(Event::GuildChanged(g));
                }
            }
            "GUILD_EMOJIS_UPDATE" => {
                if let (Some(g), Some(e)) = (get_id(d, "guild_id"), d.get("emojis").and_then(de::<Vec<Emoji>>))
                    && let Some(guild) = s.guilds.get_mut(&g)
                {
                    guild.emojis = e;
                    ev.push(Event::GuildChanged(g));
                }
            }
            "GUILD_STICKERS_UPDATE" => {
                if let (Some(g), Some(st)) = (get_id(d, "guild_id"), d.get("stickers").and_then(de::<Vec<Sticker>>))
                    && let Some(guild) = s.guilds.get_mut(&g)
                {
                    guild.stickers = st;
                    ev.push(Event::GuildChanged(g));
                }
            }
            "VOICE_STATE_UPDATE" => self.voice_state(s, d, &mut ev),
            "VOICE_SERVER_UPDATE" => self.voice_server(s, d, &mut ev),
            "CALL_CREATE" | "CALL_UPDATE" => self.call_upsert(s, t == "CALL_CREATE", d, &mut ev),
            "CALL_DELETE" => self.call_delete(s, d, &mut ev),
            t if t.starts_with("STREAM_") => {
                crate::stream::dispatch(t, d, &mut ev);
            }
            "RELATIONSHIP_ADD" | "RELATIONSHIP_UPDATE" => {
                if let Some(r) = relationship_of(s, d) {
                    match s.relationships.get_mut(&r.user_id) {
                        // UPDATE may only carry what changed
                        Some(old) if t == "RELATIONSHIP_UPDATE" => {
                            if d.get("type").is_some() {
                                old.kind = r.kind;
                            }
                            if d.get("nickname").is_some() {
                                old.nickname = r.nickname;
                            }
                        }
                        _ => {
                            s.relationships.insert(r.user_id, r);
                        }
                    }
                    ev.push(Event::RelationshipsChanged);
                }
            }
            "RELATIONSHIP_REMOVE" => {
                if let Some(u) = get_id(d, "id") {
                    s.relationships.remove(&u);
                    ev.push(Event::RelationshipsChanged);
                }
            }
            "USER_UPDATE" => {
                if let Some(mut u) = de::<User>(d)
                    && u.id == s.me.id
                {
                    if d.get("premium_type").is_none() {
                        u.premium_type = s.me.premium_type;
                    }
                    s.users.insert(u.id, u.clone());
                    s.me = u;
                    ev.push(Event::UserChanged { user: s.me.id });
                }
            }
            "USER_GUILD_SETTINGS_UPDATE" => {
                let (key, set) = guild_settings_of(d);
                s.guild_settings.insert(key, set);
                ev.push(Event::SettingsChanged);
            }
            "USER_SETTINGS_PROTO_UPDATE" => {
                let settings = d.get("settings").unwrap_or(d);
                let ty = settings.get("type").and_then(Value::as_u64).unwrap_or(1);
                if ty == 1
                    && let Some(p) = settings.get("proto").and_then(Value::as_str)
                {
                    apply_settings_proto(s, p);
                    ev.push(Event::SettingsChanged);
                }
            }
            "SESSIONS_REPLACE" => {}
            _ => {}
        }
        ev
    }

    // ---- READY ----------------------------------------------------------

    fn ready(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        // Start fresh, but keep loaded message windows (and the message
        // logger's kept deletes) so the UI doesn't lose its scroll position.
        let messages = std::mem::take(&mut s.messages);
        let logged = std::mem::take(&mut s.logged_deletes);
        *s = Store::default();
        s.messages = messages;
        s.logged_deletes = logged;

        if let Some(me) = d.get("user").and_then(de::<User>) {
            s.me = me.clone();
            s.users.insert(me.id, me);
        }
        for u in arr(d, "users") {
            upsert_user(s, u);
        }
        self.ready_guilds.clear();
        let merged: Vec<&Value> = arr(d, "merged_members").collect();
        for (i, g) in arr(d, "guilds").enumerate() {
            if let Some(id) = guild_create(s, g) {
                self.ready_guilds.push(id);
                if let Some(ms) = merged.get(i).and_then(|m| m.as_array()) {
                    for m in ms {
                        upsert_member(s, id, m, None);
                    }
                }
            }
        }
        for c in arr(d, "private_channels") {
            if let Some(ch) = de::<Channel>(c) {
                insert_channel(s, ch, None, c.get("recipients"));
            }
        }
        for r in arr(d, "relationships") {
            if let Some(r) = relationship_of(s, r) {
                s.relationships.insert(r.user_id, r);
            }
        }
        let rs_entries = d.get("read_state").map(|r| r.get("entries").unwrap_or(r));
        for e in rs_entries.and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
            if e.get("read_state_type").and_then(Value::as_u64).unwrap_or(0) != 0 {
                continue;
            }
            if let Some(c) = get_id(e, "id") {
                s.read_states.insert(
                    c,
                    ReadState {
                        last_message_id: get_id(e, "last_message_id").filter(|m| m.0 != 0),
                        mention_count: e.get("mention_count").and_then(Value::as_u64).unwrap_or(0) as u32,
                    },
                );
            }
        }
        let ugs = d.get("user_guild_settings").map(|r| r.get("entries").unwrap_or(r));
        for e in ugs.and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
            let (k, v) = guild_settings_of(e);
            s.guild_settings.insert(k, v);
        }
        if let Some(p) = d.get("user_settings_proto").and_then(Value::as_str) {
            apply_settings_proto(s, p);
        }
        s.session_id = d.get("session_id").and_then(Value::as_str).map(str::to_owned);
        // Our own presence from the session list, if settings didn't say.
        if s.status == Status::Offline
            && let Some(st) = arr(d, "sessions").find_map(|x| x.get("status").and_then(Value::as_str))
        {
            s.status = crate::proto::parse_status(st);
        }
        // Windows that missed messages while we were away.
        for (c, w) in s.messages.iter_mut() {
            let newest = w.messages.iter().rev().find(|m| !m.local.pending).map(|m| m.id);
            if let (Some(last), Some(newest)) = (s.channels.get(c).and_then(|ch| ch.last_message_id), newest)
                && last > newest
            {
                w.has_more_after = true;
            }
            w.loading = false;
        }
        s.ready = true;
        ev.push(Event::Ready);
    }

    fn ready_supplemental(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        if let Some(mp) = d.get("merged_presences") {
            for p in arr(mp, "friends") {
                if let Some(u) = get_id(p, "user_id").or_else(|| p.get("user").and_then(|u| get_id(u, "id"))) {
                    s.presences.insert(u, presence_of(p));
                }
            }
            for (i, list) in arr(mp, "guilds").enumerate() {
                let _guild = self.ready_guilds.get(i);
                for p in list.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                    if let Some(u) = get_id(p, "user_id").or_else(|| p.get("user").and_then(|u| get_id(u, "id"))) {
                        s.presences.insert(u, presence_of(p));
                    }
                }
            }
        }
        for (i, list) in arr(d, "merged_members").enumerate() {
            if let Some(&g) = self.ready_guilds.get(i) {
                for m in list.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
                    upsert_member(s, g, m, None);
                }
            }
        }
        for g in arr(d, "guilds") {
            if let Some(gid) = get_id(g, "id") {
                let mut map = HashMap::new();
                for v in arr(g, "voice_states") {
                    if let Some(mut vs) = de::<VoiceState>(v) {
                        vs.guild_id = Some(gid);
                        if let Some(m) = v.get("member") {
                            upsert_member(s, gid, m, Some(vs.user_id));
                        }
                        map.insert(vs.user_id, vs);
                    }
                }
                if !map.is_empty() {
                    s.voice_states.insert(gid, map);
                }
            }
        }
        for c in arr(d, "lazy_private_channels") {
            if let Some(ch) = de::<Channel>(c) {
                insert_channel(s, ch, None, c.get("recipients"));
            }
        }
        ev.push(Event::Ready);
    }

    // ---- messages -------------------------------------------------------

    fn message_create(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        let Some(mut msg) = de::<Message>(d) else { return };
        let c = msg.channel_id;
        if msg.guild_id.is_none() {
            msg.guild_id = s.channels.get(&c).and_then(|ch| ch.guild_id);
        }
        absorb_message_refs(s, &msg, d);
        let me = s.me.id;
        let author = msg.author.id;
        let id = msg.id;
        let guild = msg.guild_id;

        if let Some(ch) = s.channels.get_mut(&c) {
            ch.last_message_id = ch.last_message_id.max(Some(id));
            if ch.kind.is_thread() {
                ch.message_count = Some(ch.message_count.unwrap_or(0) + 1);
            }
        }
        if s.typing.get_mut(&c).and_then(|m| m.remove(&author)).is_some() {
            ev.push(Event::TypingChanged { channel: c });
        }
        let nonce = nonce_str(&msg.nonce);
        let mentioned = self.is_mention(s, &msg);
        if let Some(w) = s.messages.get_mut(&c) {
            insert_live(w, msg, nonce.as_deref());
            ev.push(Event::MessagesChanged { channel: c });
        }
        if author == me {
            s.read_states.insert(c, ReadState { last_message_id: Some(id), mention_count: 0 });
            ev.push(Event::ReadStateChanged { channel: c });
            return;
        }
        ev.push(Event::ReadStateChanged { channel: c });
        let focused = *self.focused.lock() == Some(c);
        if mentioned {
            if !focused {
                s.read_states.entry(c).or_default().mention_count += 1;
            }
            ev.push(Event::Mentioned { channel: c, message: id });
        }
        if notify_level_allows(s, guild, c, mentioned) {
            ev.push(Event::MessageNotify { channel: c, message: id });
        }
    }

    /// Does this message mention us (badge-worthy), respecting suppress
    /// settings and DM mutes?
    fn is_mention(&self, s: &Store, msg: &Message) -> bool {
        let me = s.me.id;
        if msg.author.id == me || me == Id(0) {
            return false;
        }
        let Some(ch) = s.channels.get(&msg.channel_id) else { return msg.mentions.iter().any(|u| u.id == me) };
        if ch.kind.is_private() {
            return !s.is_channel_muted(ch.id);
        }
        if msg.mentions.iter().any(|u| u.id == me) {
            return true;
        }
        let set = ch.guild_id.and_then(|g| s.guild_settings.get(&g));
        if msg.mention_everyone && !set.is_some_and(|x| x.suppress_everyone) {
            return true;
        }
        if !msg.mention_roles.is_empty() && !set.is_some_and(|x| x.suppress_roles) {
            let roles = ch.guild_id.and_then(|g| s.members.get(&g)).and_then(|m| m.get(&me)).map(|m| m.roles.as_slice());
            if roles.is_some_and(|r| msg.mention_roles.iter().any(|x| r.contains(x))) {
                return true;
            }
        }
        false
    }

    fn message_update(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        let (Some(c), Some(id)) = (get_id(d, "channel_id"), get_id(d, "id")) else { return };
        if let Some(a) = d.get("author") {
            upsert_user(s, a);
        }
        let log = self.log_deletes;
        let Some(w) = s.messages.get_mut(&c) else { return };
        let Some(m) = w.messages.iter_mut().find(|m| m.id == id) else { return };
        let Ok(Value::Object(mut cur)) = serde_json::to_value(&*m) else { return };
        if let Value::Object(upd) = d {
            for (k, v) in upd {
                cur.insert(k.clone(), v.clone());
            }
        }
        let Some(mut new) = de::<Message>(&Value::Object(cur)) else { return };
        new.local = std::mem::take(&mut m.local);
        if log && !new.local.pending && d.get("content").is_some() && new.content != m.content {
            let at = m
                .edited_timestamp
                .as_deref()
                .and_then(parse_iso8601_ms)
                .unwrap_or(m.created_ms() as i64);
            let old = std::mem::take(&mut m.content);
            if self.hooks.is_some() {
                self.log_ops.push(crate::msglog_hook::LogOp::Edited { channel: c, id, old: old.clone() });
            }
            new.local.edits.push((old, at));
        }
        *m = new;
        ev.push(Event::MessagesChanged { channel: c });
    }

    /// True if the window changed.
    fn delete_message(&mut self, s: &mut Store, c: Id, m: Id) -> bool {
        if self.log_deletes && self.hooks.is_some() {
            let held = s.messages.get(&c).and_then(|w| w.messages.iter().find(|x| x.id == m));
            // Pending echoes aren't logged; a repeat delete isn't logged twice.
            if !held.is_some_and(|x| x.local.pending || x.local.deleted_at.is_some()) {
                let message = held.map(|x| Box::new(x.clone()));
                self.log_ops.push(crate::msglog_hook::LogOp::Deleted { channel: c, id: m, message });
            }
        }
        let Some(w) = s.messages.get_mut(&c) else { return false };
        let Some(pos) = w.messages.iter().position(|x| x.id == m) else { return false };
        if self.log_deletes && !w.messages[pos].local.pending {
            if w.messages[pos].local.deleted_at.is_none() {
                w.messages[pos].local.deleted_at = Some(now_ms() as i64);
                s.logged_deletes.insert(m);
            }
        } else {
            w.messages.remove(pos);
        }
        true
    }

    // ---- voice ----------------------------------------------------------

    fn voice_state(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        let Some(mut vs) = de::<VoiceState>(d) else { return };
        let user = vs.user_id;
        if let (Some(g), Some(m)) = (vs.guild_id, d.get("member")) {
            upsert_member(s, g, m, Some(user));
        }
        // Remove the user's previous state wherever it was.
        let mut touched: HashSet<Id> = HashSet::new();
        for (k, map) in s.voice_states.iter_mut() {
            if map.remove(&user).is_some() {
                touched.insert(*k);
            }
        }
        s.voice_states.retain(|_, m| !m.is_empty());
        if let Some(chan) = vs.channel_id {
            let key = vs.guild_id.unwrap_or(chan);
            if vs.guild_id.is_none() {
                vs.guild_id = s.channels.get(&chan).and_then(|c| c.guild_id);
            }
            s.voice_states.entry(key).or_default().insert(user, vs.clone());
            touched.insert(key);
        }
        for k in touched {
            ev.push(Event::VoiceStatesChanged { server: k });
        }
        if user == s.me.id {
            if vs.channel_id.is_none() {
                self.pending_voice = None;
            } else {
                self.try_voice_ready(s, ev);
            }
        }
    }

    fn voice_server(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        let (Some(token), Some(endpoint)) = (d.get("token").and_then(Value::as_str), d.get("endpoint").and_then(Value::as_str)) else {
            // endpoint null: the voice server is being reallocated; wait.
            return;
        };
        let Some(server_id) = get_id(d, "guild_id").or_else(|| get_id(d, "channel_id")) else { return };
        let endpoint = endpoint.trim_start_matches("wss://").to_owned();
        self.pending_voice = Some(PendingVoiceServer { token: token.to_owned(), endpoint, server_id });
        self.try_voice_ready(s, ev);
    }

    fn try_voice_ready(&mut self, s: &Store, ev: &mut Vec<Event>) {
        let Some(p) = &self.pending_voice else { return };
        let me = s.me.id;
        let Some(vs) = s.voice_states.get(&p.server_id).and_then(|m| m.get(&me)) else { return };
        let Some(channel_id) = vs.channel_id else { return };
        let session_id = if vs.session_id.is_empty() { s.session_id.clone().unwrap_or_default() } else { vs.session_id.clone() };
        if session_id.is_empty() {
            return;
        }
        ev.push(Event::VoiceServer(VoiceConnectInfo {
            endpoint: p.endpoint.clone(),
            token: p.token.clone(),
            session_id,
            server_id: p.server_id,
            channel_id,
            user_id: me,
        }));
        self.pending_voice = None;
    }

    // ---- DM / group DM calls ----------------------------------------------

    /// CALL_CREATE / CALL_UPDATE: `{channel_id, message_id, region, ringing,
    /// voice_states (create only), unavailable}`. A fresh connection gets a
    /// CALL_CREATE for every ongoing call after READY.
    fn call_upsert(&mut self, s: &mut Store, create: bool, d: &Value, ev: &mut Vec<Event>) {
        let Some(ch) = get_id(d, "channel_id") else { return };
        let c = s.calls.entry(ch).or_insert_with(|| Call { channel_id: ch, ..Default::default() });
        if let Some(m) = get_id(d, "message_id") {
            c.message_id = Some(m);
        }
        if let Some(r) = d.get("region").and_then(Value::as_str) {
            c.region = Some(r.to_owned());
        }
        if d.get("ringing").is_some() {
            c.ringing = arr(d, "ringing").filter_map(vid).collect();
        }
        c.unavailable = bool_of(d, "unavailable");
        if create {
            for v in arr(d, "voice_states") {
                let mut v = v.clone();
                if v.get("channel_id").is_none_or(Value::is_null) {
                    v["channel_id"] = Value::String(ch.to_string());
                }
                self.voice_state(s, &v, ev);
            }
        }
        ev.push(Event::CallChanged { channel: ch });
    }

    /// CALL_DELETE: the call ended (everyone left), or with `unavailable`
    /// its voice server went down and it will come back.
    fn call_delete(&mut self, s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
        let Some(ch) = get_id(d, "channel_id") else { return };
        if bool_of(d, "unavailable") {
            if let Some(c) = s.calls.get_mut(&ch) {
                c.unavailable = true;
            }
        } else {
            s.calls.remove(&ch);
            // Stale participants go with it; our own state stays until our
            // VOICE_STATE_UPDATE says otherwise (the voice session owns it).
            let me = s.me.id;
            if let Some(m) = s.voice_states.get_mut(&ch) {
                m.retain(|u, _| *u == me);
                if m.is_empty() {
                    s.voice_states.remove(&ch);
                }
                ev.push(Event::VoiceStatesChanged { server: ch });
            }
        }
        ev.push(Event::CallChanged { channel: ch });
    }
}

fn nonce_str(n: &Option<Value>) -> Option<String> {
    match n.as_ref()? {
        Value::String(s) => Some(s.clone()),
        Value::Number(x) => Some(x.to_string()),
        _ => None,
    }
}

/// Insert a live (gateway) message into a window: replace our pending
/// echo with the same nonce, replace an existing copy, or append.
pub(crate) fn insert_live(w: &mut ChannelMessages, msg: Message, nonce: Option<&str>) {
    if let Some(n) = nonce
        && let Some(pos) = w.messages.iter().position(|m| m.local.pending && nonce_str(&m.nonce).as_deref() == Some(n))
    {
        w.messages.remove(pos);
    }
    if let Some(m) = w.messages.iter_mut().find(|m| m.id == msg.id) {
        let local = std::mem::take(&mut m.local);
        *m = msg;
        m.local = LocalMeta { pending: false, failed: false, ..local };
        return;
    }
    if w.has_more_after {
        return;
    }
    // Keep order; pending echoes stay last.
    let first_pending = w.messages.iter().position(|m| m.local.pending || m.local.failed).unwrap_or(w.messages.len());
    let pos = w.messages.range(..first_pending).rposition(|m| m.id < msg.id).map(|p| p + 1).unwrap_or(0);
    if pos == 0 && first_pending > 0 && w.has_more_before {
        // older than the loaded window: it belongs to history we don't hold
        return;
    }
    w.messages.insert(pos, msg);
    while w.messages.len() > MAX_MESSAGES_PER_CHANNEL {
        w.messages.pop_front();
        w.has_more_before = true;
    }
}

/// Merge a REST history page (newest first, as Discord returns it).
/// `before == None` replaces the window (keeping pending echoes and the
/// logger's deleted messages that fall inside it).
pub(crate) fn apply_history(s: &mut Store, c: Id, mut page: Vec<Message>, before: Option<Id>, limit: usize) {
    page.sort_by_key(|m| m.id);
    let full = page.len() >= limit;
    let w = s.messages.entry(c).or_default();
    w.loading = false;
    match before {
        None => {
            let old: Vec<Message> = std::mem::take(&mut w.messages).into();
            let oldest_new = page.first().map(|m| m.id).unwrap_or(Id(0));
            let mut locals: HashMap<Id, LocalMeta> = HashMap::new();
            let mut keep: Vec<Message> = Vec::new();
            for m in old {
                if m.local.pending || m.local.failed || (m.local.deleted_at.is_some() && m.id >= oldest_new) {
                    keep.push(m);
                } else if !m.local.edits.is_empty() {
                    locals.insert(m.id, m.local);
                }
            }
            for m in page.iter_mut() {
                if let Some(l) = locals.remove(&m.id) {
                    m.local = l;
                }
            }
            let (echoes, deleted): (Vec<Message>, Vec<Message>) = keep.into_iter().partition(|m| m.local.pending || m.local.failed);
            let ids = page_ids(&page);
            page.extend(deleted.into_iter().filter(|d| !ids.contains(&d.id)));
            page.sort_by_key(|m| m.id);
            page.dedup_by_key(|m| m.id);
            page.extend(echoes);
            w.messages = page.into();
            w.has_more_before = full;
            w.has_more_after = false;
        }
        Some(b) => {
            let oldest = w.messages.iter().find(|m| !m.local.pending).map(|m| m.id).unwrap_or(b);
            for m in page.into_iter().rev() {
                if m.id < oldest && !w.messages.iter().any(|x| x.id == m.id) {
                    w.messages.push_front(m);
                }
            }
            w.has_more_before = full;
            while w.messages.len() > MAX_MESSAGES_PER_CHANNEL {
                w.messages.pop_back();
                w.has_more_after = true;
            }
        }
    }
}

fn page_ids(p: &[Message]) -> HashSet<Id> {
    p.iter().map(|m| m.id).collect()
}

/// Merge a page of newer messages (`after=`) onto the end of the window.
/// The window reaches the present once a page comes back short (or holds
/// the channel's last message).
pub(crate) fn apply_newer(s: &mut Store, c: Id, mut page: Vec<Message>, after: Id, limit: usize) {
    page.sort_by_key(|m| m.id);
    let last = s.channels.get(&c).and_then(|ch| ch.last_message_id);
    let w = s.messages.entry(c).or_default();
    w.loading = false;
    let newest = w.messages.iter().rev().find(|m| !m.local.pending && !m.local.failed).map(|m| m.id).unwrap_or(Id(0));
    // Stale: the window moved since the request (Jump to present, another
    // jump, or a message arrived). Merging would leave a gap or re-detach.
    if newest != after || !w.has_more_after {
        return;
    }
    let first_pending = w.messages.iter().position(|m| m.local.pending || m.local.failed).unwrap_or(w.messages.len());
    let mut at = first_pending;
    let reached = page.len() < limit || page.last().zip(last).is_some_and(|(n, l)| n.id >= l);
    for m in page {
        if m.id > newest && !w.messages.iter().any(|x| x.id == m.id) {
            w.messages.insert(at, m);
            at += 1;
        }
    }
    w.has_more_after = !reached;
    while w.messages.len() > MAX_MESSAGES_PER_CHANNEL {
        w.messages.pop_front();
        w.has_more_before = true;
    }
}

/// Replace the window with the page around `target`.
pub(crate) fn apply_around(s: &mut Store, c: Id, mut page: Vec<Message>, target: Id, limit: usize) {
    page.sort_by_key(|m| m.id);
    let last = s.channels.get(&c).and_then(|ch| ch.last_message_id);
    let w = s.messages.entry(c).or_default();
    let older = page.iter().filter(|m| m.id < target).count();
    let newest = page.last().map(|m| m.id);
    w.loading = false;
    w.has_more_before = older >= limit / 2 - 1 || page.len() >= limit;
    w.has_more_after = match (last, newest) {
        (Some(l), Some(n)) => l > n,
        _ => false,
    };
    w.messages = page.into();
}

/// Users/members carried by a message (author, mentions, referenced).
fn absorb_message_refs(s: &mut Store, msg: &Message, d: &Value) {
    if msg.webhook_id.is_none() && msg.author.id != Id(0) && !msg.author.username.is_empty() {
        let mut u = msg.author.clone();
        if let Some(old) = s.users.get(&u.id)
            && u.premium_type.is_none()
        {
            u.premium_type = old.premium_type;
        }
        s.users.insert(u.id, u);
    }
    if let Some(g) = msg.guild_id {
        if let Some(m) = d.get("member") {
            upsert_member(s, g, m, Some(msg.author.id));
        }
        for u in arr(d, "mentions") {
            if let (Some(m), Some(uid)) = (u.get("member"), get_id(u, "id")) {
                upsert_member(s, g, m, Some(uid));
            }
        }
    }
    for u in arr(d, "mentions") {
        upsert_user(s, u);
    }
}

pub(crate) fn absorb_rest_messages(s: &mut Store, msgs: &[Message]) {
    for m in msgs {
        if m.webhook_id.is_none() && !m.author.username.is_empty() && !s.users.contains_key(&m.author.id) {
            s.users.insert(m.author.id, m.author.clone());
        }
        for u in &m.mentions {
            s.users.entry(u.id).or_insert_with(|| u.clone());
        }
    }
}

// ---- reactions ------------------------------------------------------------

fn same_emoji(a: &Emoji, b: &Emoji) -> bool {
    match (a.id, b.id) {
        (Some(x), Some(y)) => x == y,
        (None, None) => a.name == b.name,
        _ => false,
    }
}

fn reaction(s: &mut Store, t: &str, d: &Value) -> Option<Id> {
    let c = get_id(d, "channel_id")?;
    let mid = get_id(d, "message_id")?;
    let me = s.me.id;
    let user = get_id(d, "user_id");
    let burst = bool_of(d, "burst") || d.get("type").and_then(Value::as_u64) == Some(1);
    let emoji = d.get("emoji").and_then(de::<Emoji>);
    let w = s.messages.get_mut(&c)?;
    let m = w.messages.iter_mut().find(|m| m.id == mid)?;
    match t {
        "MESSAGE_REACTION_ADD" => {
            let emoji = emoji?;
            let mine = user == Some(me);
            match m.reactions.iter_mut().find(|r| same_emoji(&r.emoji, &emoji)) {
                // Our own add when already counted (a replay after a resume, or
                // a duplicate delivery) must not count twice.
                Some(r) if mine && (if burst { r.me_burst } else { r.me }) => {}
                Some(r) => {
                    r.count += 1;
                    if mine {
                        if burst { r.me_burst = true } else { r.me = true }
                    }
                }
                None => m.reactions.push(Reaction {
                    emoji,
                    count: 1,
                    me: mine && !burst,
                    me_burst: mine && burst,
                    burst_colors: d.get("burst_colors").and_then(de::<Vec<String>>).unwrap_or_default(),
                }),
            }
        }
        "MESSAGE_REACTION_REMOVE" => {
            let emoji = emoji?;
            if let Some(pos) = m.reactions.iter().position(|r| same_emoji(&r.emoji, &emoji)) {
                let r = &mut m.reactions[pos];
                let mine = user == Some(me);
                // Our own remove when not counted: nothing to undo.
                if mine && !(if burst { r.me_burst } else { r.me }) {
                    return Some(c);
                }
                r.count = r.count.saturating_sub(1);
                if mine {
                    if burst { r.me_burst = false } else { r.me = false }
                }
                if r.count == 0 {
                    m.reactions.remove(pos);
                }
            }
        }
        "MESSAGE_REACTION_REMOVE_ALL" => m.reactions.clear(),
        "MESSAGE_REACTION_REMOVE_EMOJI" => {
            let emoji = emoji?;
            m.reactions.retain(|r| !same_emoji(&r.emoji, &emoji));
        }
        _ => return None,
    }
    Some(c)
}

// ---- notification policy --------------------------------------------------

/// Should a non-focused new message produce a desktop-notification candidate?
fn notify_level_allows(s: &Store, guild: Option<Id>, c: Id, mentioned: bool) -> bool {
    let key = guild.unwrap_or(Id(0));
    let set = s.guild_settings.get(&key);
    let ch = s.channels.get(&c);
    let private = ch.is_some_and(|c| c.kind.is_private()) || guild.is_none();
    if s.is_channel_muted(c) {
        return false;
    }
    if private {
        return true;
    }
    if set.is_some_and(|x| x.muted) {
        return false;
    }
    let parent = ch.and_then(|c| c.parent_id);
    let level = set
        .and_then(|x| x.channel_notifications.get(&c).or_else(|| parent.and_then(|p| x.channel_notifications.get(&p))).copied())
        .or_else(|| set.map(|x| x.message_notifications).filter(|l| *l != 3))
        .unwrap_or_else(|| s.guilds.get(&key).map(|g| g.default_message_notifications).unwrap_or(1));
    match level {
        0 => true,
        1 => mentioned,
        _ => false,
    }
}

// ---- guilds / channels / members -----------------------------------------

/// v9 user-account guilds nest most fields in `properties`.
fn normalize_guild(g: &Value) -> Value {
    let mut out = g.clone();
    if let (Some(Value::Object(props)), Value::Object(o)) = (g.get("properties"), &mut out) {
        for (k, v) in props {
            o.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    out
}

fn guild_create(s: &mut Store, g: &Value) -> Option<Id> {
    let id = get_id(g, "id")?;
    if bool_of(g, "unavailable") && g.get("channels").is_none() && g.get("properties").is_none() {
        s.guilds.entry(id).or_insert_with(|| Guild { id, unavailable: true, ..Default::default() });
        return Some(id);
    }
    let n = normalize_guild(g);
    let mut guild: Guild = de(&n)?;
    guild.unavailable = false;
    s.guilds.insert(id, guild);
    // channels + threads
    if let Some(old) = s.guild_channels.remove(&id) {
        for c in old {
            s.channels.remove(&c);
        }
    }
    for c in arr(&n, "channels").chain(arr(&n, "threads")) {
        if let Some(ch) = de::<Channel>(c) {
            insert_channel(s, ch, Some(id), None);
        }
    }
    for m in arr(&n, "members") {
        upsert_member(s, id, m, None);
    }
    for p in arr(&n, "presences") {
        if let Some(u) = p.get("user").and_then(|u| get_id(u, "id")).or_else(|| get_id(p, "user_id")) {
            s.presences.insert(u, presence_of(p));
        }
    }
    let mut vmap = HashMap::new();
    for v in arr(&n, "voice_states") {
        if let Some(mut vs) = de::<VoiceState>(v) {
            vs.guild_id = Some(id);
            vmap.insert(vs.user_id, vs);
        }
    }
    if !vmap.is_empty() {
        s.voice_states.insert(id, vmap);
    }
    Some(id)
}

fn guild_update(s: &mut Store, d: &Value) -> Option<Id> {
    let id = get_id(d, "id")?;
    let n = normalize_guild(d);
    let mut new: Guild = de(&n)?;
    if let Some(old) = s.guilds.get(&id) {
        if n.get("roles").is_none() {
            new.roles = old.roles.clone();
        }
        if n.get("emojis").is_none() {
            new.emojis = old.emojis.clone();
        }
        if n.get("stickers").is_none() {
            new.stickers = old.stickers.clone();
        }
        if n.get("member_count").is_none() {
            new.member_count = old.member_count;
        }
    }
    s.guilds.insert(id, new);
    Some(id)
}

fn remove_guild(s: &mut Store, id: Id) {
    s.guilds.remove(&id);
    if let Some(chs) = s.guild_channels.remove(&id) {
        for c in chs {
            s.channels.remove(&c);
            s.messages.remove(&c);
            s.read_states.remove(&c);
            s.typing.remove(&c);
        }
    }
    s.members.remove(&id);
    s.member_lists.remove(&id);
    s.voice_states.remove(&id);
}

pub(crate) fn insert_channel(s: &mut Store, mut ch: Channel, guild: Option<Id>, recipients: Option<&Value>) {
    if ch.guild_id.is_none() {
        ch.guild_id = guild;
    }
    if let Some(Value::Array(rs)) = recipients {
        let mut ids = Vec::new();
        for r in rs {
            if let Some(uid) = upsert_user(s, r) {
                ids.push(uid);
            }
        }
        if ch.recipient_ids.is_empty() {
            ch.recipient_ids = ids;
        }
    }
    if let Some(old) = s.channels.get(&ch.id) {
        ch.last_message_id = ch.last_message_id.max(old.last_message_id);
        if ch.permission_overwrites.is_empty() && !old.permission_overwrites.is_empty() && ch.kind.is_thread() {
            ch.permission_overwrites = old.permission_overwrites.clone();
        }
    }
    let id = ch.id;
    match ch.guild_id {
        Some(g) if !ch.kind.is_private() => {
            let list = s.guild_channels.entry(g).or_default();
            if !list.contains(&id) {
                list.push(id);
            }
        }
        _ => {
            if !s.private_channels.contains(&id) {
                s.private_channels.push(id);
            }
        }
    }
    s.channels.insert(id, ch);
}

fn remove_channel(s: &mut Store, id: Id) {
    if let Some(ch) = s.channels.remove(&id) {
        if let Some(g) = ch.guild_id
            && let Some(l) = s.guild_channels.get_mut(&g)
        {
            l.retain(|c| *c != id);
        }
        s.private_channels.retain(|c| *c != id);
    }
    s.messages.remove(&id);
    s.read_states.remove(&id);
    s.typing.remove(&id);
}

fn thread_list_sync(s: &mut Store, d: &Value, ev: &mut Vec<Event>) {
    let Some(g) = get_id(d, "guild_id") else { return };
    let scope: Option<HashSet<Id>> = d.get("channel_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(vid).collect());
    let incoming: Vec<Channel> = arr(d, "threads").filter_map(de::<Channel>).collect();
    let keep: HashSet<Id> = incoming.iter().map(|t| t.id).collect();
    let stale: Vec<Id> = s
        .guild_channels
        .get(&g)
        .map(|l| {
            l.iter()
                .filter_map(|c| s.channels.get(c))
                .filter(|c| c.kind.is_thread() && !keep.contains(&c.id))
                .filter(|c| scope.as_ref().is_none_or(|sc| c.parent_id.is_some_and(|p| sc.contains(&p))))
                .filter(|c| !c.thread_metadata.as_ref().is_some_and(|m| m.archived))
                .map(|c| c.id)
                .collect()
        })
        .unwrap_or_default();
    for c in stale {
        remove_channel(s, c);
        ev.push(Event::ChannelRemoved(c));
    }
    for t in incoming {
        let id = t.id;
        insert_channel(s, t, Some(g), None);
        ev.push(Event::ChannelChanged(id));
    }
}

/// Cache a user object; returns its id. Partial users (no username) only
/// fill in an unknown entry.
pub(crate) fn upsert_user(s: &mut Store, v: &Value) -> Option<Id> {
    let u: User = de(v)?;
    if u.id == Id(0) {
        return None;
    }
    let id = u.id;
    if u.username.is_empty() {
        s.users.entry(id).or_insert(u);
        return Some(id);
    }
    let mut u = u;
    if let Some(old) = s.users.get(&id)
        && v.get("premium_type").is_none()
    {
        u.premium_type = old.premium_type;
    }
    if id == s.me.id {
        let pt = s.me.premium_type;
        s.me = u.clone();
        if s.me.premium_type.is_none() {
            s.me.premium_type = pt;
        }
    }
    s.users.insert(id, u);
    Some(id)
}

/// Cache a member (and its user); `uid` for members without `user`.
pub(crate) fn upsert_member(s: &mut Store, g: Id, v: &Value, uid: Option<Id>) -> Option<Id> {
    let mut m: Member = de(v)?;
    let id = match v.get("user") {
        Some(u) => upsert_user(s, u),
        None => None,
    }
    .or_else(|| get_id(v, "user_id"))
    .or(uid)?;
    m.user_id = id;
    m.user = None; // the user lives in Store::users
    if let Some(p) = v.get("presence")
        && p.is_object()
    {
        s.presences.insert(id, presence_of(p));
    }
    s.members.entry(g).or_default().insert(id, m);
    Some(id)
}

fn presence_of(p: &Value) -> Presence {
    Presence {
        status: p.get("status").and_then(de::<Status>).unwrap_or_default(),
        activities: p.get("activities").and_then(de::<Vec<Activity>>).unwrap_or_default(),
    }
}

fn relationship_of(s: &mut Store, r: &Value) -> Option<Relationship> {
    let id = get_id(r, "user_id").or_else(|| get_id(r, "id"))?;
    if let Some(u) = r.get("user") {
        upsert_user(s, u);
    }
    Some(Relationship {
        user_id: id,
        kind: RelationshipKind::from_u8(r.get("type").and_then(Value::as_u64).unwrap_or(0) as u8),
        nickname: r.get("nickname").and_then(Value::as_str).map(str::to_owned),
    })
}

fn mute_active(muted: bool, cfg: Option<&Value>) -> bool {
    if !muted {
        return false;
    }
    match cfg.and_then(|c| c.get("end_time")).and_then(Value::as_str).and_then(parse_iso8601_ms) {
        Some(end) => end > now_ms() as i64,
        None => true,
    }
}

/// One user_guild_settings entry -> (guild id or Id(0) for DMs, settings).
pub(crate) fn guild_settings_of(e: &Value) -> (Id, GuildNotifySettings) {
    let key = get_id(e, "guild_id").unwrap_or(Id(0));
    let mut set = GuildNotifySettings {
        muted: mute_active(bool_of(e, "muted"), e.get("mute_config")),
        message_notifications: e.get("message_notifications").and_then(Value::as_u64).unwrap_or(3) as u8,
        suppress_everyone: bool_of(e, "suppress_everyone"),
        suppress_roles: bool_of(e, "suppress_roles"),
        ..Default::default()
    };
    let overrides: Vec<&Value> = match e.get("channel_overrides") {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Object(o)) => o.values().collect(),
        _ => Vec::new(),
    };
    for o in overrides {
        let Some(c) = get_id(o, "channel_id") else { continue };
        if mute_active(bool_of(o, "muted"), o.get("mute_config")) {
            set.muted_channels.insert(c);
        }
        if bool_of(o, "collapsed") {
            set.collapsed_channels.insert(c);
        }
        if let Some(l) = o.get("message_notifications").and_then(Value::as_u64)
            && l != 3
        {
            set.channel_notifications.insert(c, l as u8);
        }
    }
    (key, set)
}

fn apply_settings_proto(s: &mut Store, b64: &str) {
    use base64::Engine;
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return };
    let set = crate::proto::decode_user_settings(&bytes);
    if let Some(st) = set.status {
        s.status = st;
    }
    if let Some(cs) = set.custom_status {
        s.custom_status = cs;
    }
    if let Some(f) = set.guild_folders {
        let mut folders = f;
        // Guilds only in guild_positions (old clients) become single entries.
        if let Some(pos) = set.guild_positions {
            for g in pos {
                if !folders.iter().any(|f| f.guild_ids.contains(&g)) {
                    folders.push(GuildFolder { id: None, name: None, color: None, guild_ids: vec![g] });
                }
            }
        }
        s.guild_folders = folders;
    }
}

// ---- lazy member list -----------------------------------------------------

fn list_item(s: &mut Store, g: Id, it: &Value) -> Option<MemberListItem> {
    if let Some(gr) = it.get("group") {
        let id = gr.get("id").map(|v| match v {
            Value::String(x) => x.clone(),
            other => other.to_string(),
        })?;
        return Some(MemberListItem::Group { id, count: gr.get("count").and_then(Value::as_u64).unwrap_or(0) as u32 });
    }
    let m = it.get("member")?;
    upsert_member(s, g, m, None).map(MemberListItem::Member)
}

fn member_list_update(s: &mut Store, d: &Value) -> Option<Id> {
    let g = get_id(d, "guild_id")?;
    let list_id = d.get("id").and_then(Value::as_str).unwrap_or("everyone").to_owned();
    let mut list = s.member_lists.remove(&g).unwrap_or_default();
    if list.list_id != list_id {
        list = MemberList { list_id, ..Default::default() };
    }
    if let Some(n) = d.get("member_count").and_then(Value::as_u64) {
        list.member_count = n as u32;
    }
    if let Some(n) = d.get("online_count").and_then(Value::as_u64) {
        list.online_count = n as u32;
    }
    const MAX_ROWS: usize = 250_000;
    for op in arr(d, "ops") {
        let kind = op.get("op").and_then(Value::as_str).unwrap_or("");
        let range = op.get("range").and_then(Value::as_array).and_then(|r| {
            Some((r.first()?.as_u64()? as usize, r.get(1)?.as_u64()? as usize))
        });
        let index = op.get("index").and_then(Value::as_u64).map(|i| i as usize);
        match kind {
            "SYNC" => {
                let Some((a, b)) = range else { continue };
                if a > MAX_ROWS || b > MAX_ROWS || b < a {
                    continue;
                }
                let items: Vec<Option<MemberListItem>> = arr(op, "items").map(|it| list_item(s, g, it)).collect();
                let end = (b + 1).max(a + items.len());
                if list.slots.len() < end {
                    list.slots.resize(end, None);
                }
                list.slots[a..=b].fill(None);
                for (k, it) in items.into_iter().enumerate() {
                    list.slots[a + k] = it;
                }
            }
            "INSERT" => {
                let (Some(i), Some(it)) = (index, op.get("item")) else { continue };
                if i > MAX_ROWS {
                    continue;
                }
                let item = list_item(s, g, it);
                if i <= list.slots.len() {
                    list.slots.insert(i, item);
                } else {
                    list.slots.resize(i, None);
                    list.slots.push(item);
                }
            }
            "UPDATE" => {
                let (Some(i), Some(it)) = (index, op.get("item")) else { continue };
                if i > MAX_ROWS {
                    continue;
                }
                let item = list_item(s, g, it);
                if i >= list.slots.len() {
                    list.slots.resize(i + 1, None);
                }
                list.slots[i] = item;
            }
            "DELETE" => {
                if let Some(i) = index
                    && i < list.slots.len()
                {
                    list.slots.remove(i);
                }
            }
            "INVALIDATE" => {
                if let Some((a, b)) = range {
                    for k in a..=b.min(list.slots.len().saturating_sub(1)) {
                        if k < list.slots.len() {
                            list.slots[k] = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Group headers' counts come from the top-level groups array too.
    let counts: HashMap<String, u32> = arr(d, "groups")
        .filter_map(|gr| {
            let id = match gr.get("id")? {
                Value::String(x) => x.clone(),
                other => other.to_string(),
            };
            Some((id, gr.get("count").and_then(Value::as_u64).unwrap_or(0) as u32))
        })
        .collect();
    for it in list.slots.iter_mut().flatten() {
        if let MemberListItem::Group { id, count } = it
            && let Some(c) = counts.get(id)
        {
            *count = *c;
        }
    }
    list.items = list.slots.iter().flatten().cloned().collect();
    s.member_lists.insert(g, list);
    Some(g)
}
