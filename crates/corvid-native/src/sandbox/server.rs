//! The sandbox's fake Discord: the full message history of every channel
//! (the client store only holds loaded windows, as in Live), and every
//! "server-side" effect of an action, delivered as gateway-shaped payloads
//! through corvid-discord's real dispatcher (`LocalGateway`) or as REST-shaped
//! pages through its real history merging. Pure data: no GPUI, no I/O.
// SPDX-License-Identifier: MIT

use corvid_discord::client::ForumPage;
use corvid_discord::local::{self, LocalGateway};
use corvid_discord::model::*;
use corvid_discord::{ConnectionState, Event, Store};
use serde_json::{json, Value};
use std::collections::HashMap;

/// History page size (what the client asks Discord for).
pub const PAGE: usize = 50;

/// Simulated other users.
#[derive(Clone, Debug, PartialEq)]
pub struct Chatter {
    pub on: bool,
    /// Events per second.
    pub rate: f64,
    /// Percent of chatter messages that mention us.
    pub mention_pct: u32,
    /// Only the channel being viewed (else every text channel and DM).
    pub here_only: bool,
}

impl Default for Chatter {
    fn default() -> Self {
        Chatter { on: false, rate: 1.0, mention_pct: 5, here_only: false }
    }
}

pub struct Server {
    /// channel -> every message, oldest first (ids strictly increasing).
    pub history: HashMap<Id, Vec<Message>>,
    next_id: u64,
    next_user: u64,
    rng: u64,
    gw: LocalGateway,
    pub chatter: Chatter,
    /// Simulated REST round trip (ms).
    pub latency_ms: u64,
    /// Someone answers what we send.
    pub auto_reply: bool,
    /// Gateway connected; while not, gateway events queue up and replay on
    /// reconnect (REST responses still arrive).
    pub connected: bool,
    queued: Vec<(String, Value)>,
    /// About Me texts (profiles).
    pub bios: HashMap<Id, String>,
    /// Messages whose hand-built demo AST is out of date (edited).
    pub stale_ast: Vec<Id>,
    /// Rung users pick up (after 1.5 s; in group DMs the second one a
    /// second later, the rest never). Off: nobody answers and ringing times
    /// out, to try "Ring again".
    pub call_answer: bool,
    /// `POST /channels/{id}/call/stop-ringing` requests received
    /// (channel, recipients), oldest first.
    pub stop_ringing_log: Vec<(Id, Vec<Id>)>,
    /// Bumped on every ring of a channel: timers of an older ring see a
    /// different value and do nothing.
    pub ring_epoch: HashMap<Id, u64>,
    /// State changed since the last save.
    pub dirty: bool,
}

pub fn iso(ms: i64) -> String {
    crate::demo::iso(ms)
}

impl Server {
    pub fn new(history: HashMap<Id, Vec<Message>>) -> Self {
        let mut history = history;
        for h in history.values_mut() {
            h.sort_by_key(|m| m.id);
            h.dedup_by_key(|m| m.id);
        }
        let max = history.values().flat_map(|h| h.last()).map(|m| m.id.0).max().unwrap_or(0);
        Server {
            history,
            next_id: max,
            next_user: 300,
            rng: 0x9E37_79B9_7F4A_7C15,
            gw: LocalGateway::new(false),
            chatter: Chatter::default(),
            latency_ms: 200,
            auto_reply: true,
            connected: true,
            queued: vec![],
            bios: HashMap::new(),
            stale_ast: vec![],
            dirty: false,
            call_answer: true,
            stop_ringing_log: vec![],
            ring_epoch: HashMap::new(),
        }
    }

    pub fn set_log_deletes(&mut self, on: bool) {
        self.gw.set_log_deletes(on);
    }

    pub fn set_focused(&mut self, channel: Option<Id>) {
        self.gw.set_focused(channel);
    }

    pub fn focused(&self) -> Option<Id> {
        self.gw.focused()
    }

    /// A fresh snowflake for "now", above every id handed out before.
    pub fn next_id(&mut self) -> Id {
        let now = Id::from_timestamp_ms(crate::fmt::now_ms() as u64).0;
        self.next_id = (self.next_id + 1).max(now);
        Id(self.next_id)
    }

    pub fn next_user_id(&mut self, s: &Store) -> Id {
        loop {
            self.next_user += 1;
            let id = Id(self.next_user);
            if !s.users.contains_key(&id) {
                return id;
            }
        }
    }

    pub fn ids_state(&self) -> (u64, u64, u64) {
        (self.next_id, self.next_user, self.rng)
    }

    pub fn set_ids_state(&mut self, next_id: u64, next_user: u64, rng: u64) {
        self.next_id = self.next_id.max(next_id);
        self.next_user = next_user.max(300);
        if rng != 0 {
            self.rng = rng;
        }
    }

    /// xorshift64*: deterministic, good enough for fake chatter.
    pub fn rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.rand() % n as u64) as usize }
    }

    pub fn chance(&mut self, pct: u32) -> bool {
        (self.rand() % 100) < pct as u64
    }

    // ---- gateway ------------------------------------------------------------

    /// Deliver one gateway dispatch (queued while disconnected).
    pub fn gw(&mut self, s: &mut Store, t: &str, d: Value) -> Vec<Event> {
        self.dirty = true;
        if !self.connected {
            self.queued.push((t.to_owned(), d));
            return vec![];
        }
        self.gw.apply(s, t, &d)
    }

    pub fn disconnect(&mut self) -> Vec<Event> {
        if !self.connected {
            return vec![];
        }
        self.connected = false;
        vec![Event::Connection(ConnectionState::Reconnecting(1))]
    }

    /// Reconnect and replay what was missed (as a RESUME would).
    pub fn reconnect(&mut self, s: &mut Store) -> Vec<Event> {
        if self.connected {
            return vec![];
        }
        self.connected = true;
        let mut ev = vec![Event::Connection(ConnectionState::Connected)];
        for (t, d) in std::mem::take(&mut self.queued) {
            ev.extend(self.gw.apply(s, &t, &d));
        }
        ev
    }

    pub fn queued(&self) -> usize {
        self.queued.len()
    }

    // ---- REST: history ------------------------------------------------------

    fn hist(&self, ch: Id) -> &[Message] {
        self.history.get(&ch).map(Vec::as_slice).unwrap_or(&[])
    }

    /// `GET /messages?before=` (None = newest): newest first, like Discord.
    pub fn page_before(&self, ch: Id, before: Option<Id>, limit: usize) -> Vec<Message> {
        let h = self.hist(ch);
        let end = before.map(|b| h.partition_point(|m| m.id < b)).unwrap_or(h.len());
        h[end.saturating_sub(limit)..end].iter().rev().cloned().collect()
    }

    /// `GET /messages?after=`.
    pub fn page_after(&self, ch: Id, after: Id, limit: usize) -> Vec<Message> {
        let h = self.hist(ch);
        let start = h.partition_point(|m| m.id <= after);
        h[start..(start + limit).min(h.len())].iter().rev().cloned().collect()
    }

    /// `GET /messages?around=`.
    pub fn page_around(&self, ch: Id, target: Id, limit: usize) -> Vec<Message> {
        let h = self.hist(ch);
        let at = h.partition_point(|m| m.id < target);
        let start = at.saturating_sub(limit / 2);
        let end = (start + limit).min(h.len());
        let start = end.saturating_sub(limit);
        h[start..end].iter().rev().cloned().collect()
    }

    /// Load the newest page into the store (`Client::load_messages(None)`).
    pub fn load_latest(&mut self, s: &mut Store, ch: Id) -> Vec<Event> {
        let page = self.page_before(ch, None, PAGE);
        local::apply_history(s, ch, page, None, PAGE);
        vec![Event::MessagesChanged { channel: ch }]
    }

    pub fn load_before(&mut self, s: &mut Store, ch: Id, before: Id) -> Vec<Event> {
        let page = self.page_before(ch, Some(before), PAGE);
        local::apply_history(s, ch, page, Some(before), PAGE);
        vec![Event::MessagesChanged { channel: ch }]
    }

    pub fn load_after(&mut self, s: &mut Store, ch: Id, after: Id) -> Vec<Event> {
        let page = self.page_after(ch, after, PAGE);
        local::apply_newer(s, ch, page, after, PAGE);
        vec![Event::MessagesChanged { channel: ch }]
    }

    pub fn load_around(&mut self, s: &mut Store, ch: Id, target: Id) -> Vec<Event> {
        let page = self.page_around(ch, target, PAGE);
        local::apply_around(s, ch, page, target, PAGE);
        vec![Event::MessagesChanged { channel: ch }]
    }

    /// The `n`th message (0 = oldest) of a channel's history.
    pub fn nth(&self, ch: Id, n: usize) -> Option<Id> {
        self.hist(ch).get(n).map(|m| m.id)
    }

    pub fn count(&self, ch: Id) -> usize {
        self.hist(ch).len()
    }

    pub fn message(&self, ch: Id, id: Id) -> Option<&Message> {
        let h = self.hist(ch);
        h.binary_search_by_key(&id, |m| m.id).ok().map(|i| &h[i])
    }

    fn message_mut(&mut self, ch: Id, id: Id) -> Option<&mut Message> {
        let h = self.history.get_mut(&ch)?;
        let i = h.binary_search_by_key(&id, |m| m.id).ok()?;
        Some(&mut h[i])
    }

    /// Newest message in `ch` matching `f`.
    pub fn latest_where(&self, ch: Id, f: impl Fn(&Message) -> bool) -> Option<&Message> {
        self.hist(ch).iter().rev().find(|m| f(m))
    }

    // ---- REST: search, pins, forums, profiles -------------------------------

    /// Message search: case-insensitive substring over content and embed
    /// text, newest first (25, like one page of Discord's results).
    pub fn search(&self, s: &Store, guild: Option<Id>, channel: Option<Id>, q: &str) -> Vec<Message> {
        let q = q.trim().to_lowercase();
        if q.is_empty() {
            return vec![];
        }
        let chans: Vec<Id> = match (guild, channel) {
            (Some(g), Some(c)) => vec![c].into_iter().filter(|c| s.channels.get(c).is_some_and(|x| x.guild_id == Some(g))).collect(),
            (Some(g), None) => s.guild_channels.get(&g).cloned().unwrap_or_default(),
            (None, Some(c)) => vec![c],
            (None, None) => vec![],
        };
        let hit = |m: &Message| {
            m.content.to_lowercase().contains(&q)
                || m.embeds.iter().any(|e| {
                    e.title.as_deref().is_some_and(|t| t.to_lowercase().contains(&q)) || e.description.as_deref().is_some_and(|t| t.to_lowercase().contains(&q))
                })
        };
        let mut out: Vec<Message> = chans.iter().flat_map(|c| self.hist(*c).iter()).filter(|m| hit(m)).cloned().collect();
        out.sort_by_key(|m| std::cmp::Reverse(m.id));
        out.truncate(25);
        out
    }

    pub fn pins(&self, ch: Id) -> Vec<Message> {
        self.hist(ch).iter().rev().filter(|m| m.pinned).cloned().collect()
    }

    /// Forum posts (archived included), newest activity first.
    pub fn forum(&self, s: &Store, forum: Id) -> ForumPage {
        let mut posts: Vec<&Channel> = s.channels.values().filter(|c| c.parent_id == Some(forum) && c.kind.is_thread()).collect();
        posts.sort_by_key(|c| std::cmp::Reverse(c.last_message_id.unwrap_or(c.id)));
        let mut page = ForumPage::default();
        for p in posts {
            page.posts.push(p.id);
            if let Some(m) = self.hist(p.id).first() {
                page.first_messages.insert(p.id, m.clone());
            }
        }
        page
    }

    /// `GET /users/{id}/profile` as Discord returns it.
    pub fn profile(&self, s: &Store, user: Id, guild: Option<Id>) -> Value {
        let me = s.me.id;
        let u = s.users.get(&user).cloned().unwrap_or(User { id: user, username: format!("user{user}"), ..Default::default() });
        let both = |g: &Id| s.members.get(g).is_some_and(|m| m.contains_key(&me) && m.contains_key(&user));
        let mut mutual_guilds: Vec<Value> = if user == me {
            vec![]
        } else {
            let mut gs: Vec<Id> = s.guilds.keys().copied().filter(both).collect();
            gs.sort();
            gs.into_iter().map(|g| json!({ "id": g, "nick": s.members[&g][&user].nick })).collect()
        };
        mutual_guilds.truncate(100);
        // Their friends, in the sandbox: our friends they share a server with.
        let friends: Vec<Value> = if user == me {
            vec![]
        } else {
            let mut f: Vec<&User> = s
                .relationships
                .values()
                .filter(|r| r.kind == RelationshipKind::Friend && r.user_id != user)
                .filter(|r| s.members.values().any(|m| m.contains_key(&r.user_id) && m.contains_key(&user)))
                .filter_map(|r| s.users.get(&r.user_id))
                .collect();
            f.sort_by_key(|u| u.id);
            f.into_iter().map(|u| serde_json::to_value(u).unwrap_or_default()).collect()
        };
        let member = guild.and_then(|g| s.members.get(&g)).and_then(|m| m.get(&user));
        let bio = self.bios.get(&user).cloned().unwrap_or_else(|| default_bio(&u));
        let mut v = json!({
            "user": u,
            "user_profile": { "bio": bio, "pronouns": if user.0 % 3 == 0 { "they/them" } else { "" }, "accent_color": 0x89b4fa_u32 + (user.0 as u32 % 7) * 0x1010 },
            "mutual_guilds": mutual_guilds,
            "mutual_friends": friends,
            "connected_accounts": if user.0 % 2 == 1 { json!([{ "type": "github", "name": u.username, "verified": true }]) } else { json!([]) },
        });
        if let Some(m) = member {
            v["guild_member"] = json!({
                "nick": m.nick,
                "roles": m.roles,
                "joined_at": m.joined_at.clone().unwrap_or_else(|| iso(crate::fmt::now_ms() - 86_400_000 * (30 + user.0 as i64 % 400))),
            });
        }
        v
    }

    // ---- messages -----------------------------------------------------------

    /// A message by `author` in `ch`, with mentions parsed from `<@id>`.
    pub fn compose(&mut self, s: &Store, ch: Id, author: Id, content: &str) -> Message {
        let id = self.next_id();
        build_message(s, id, ch, author, content)
    }

    fn remember(&mut self, m: &Message) {
        let h = self.history.entry(m.channel_id).or_default();
        match h.last() {
            Some(l) if l.id >= m.id => {
                let at = h.partition_point(|x| x.id < m.id);
                if h.get(at).is_some_and(|x| x.id == m.id) {
                    h[at] = m.clone();
                } else {
                    h.insert(at, m.clone());
                }
            }
            _ => h.push(m.clone()),
        }
    }

    /// Someone (anyone but the REST caller) posts: history + MESSAGE_CREATE.
    pub fn post(&mut self, s: &mut Store, m: Message) -> Vec<Event> {
        self.remember(&m);
        let d = serde_json::to_value(&m).unwrap_or_default();
        self.gw(s, "MESSAGE_CREATE", d)
    }

    /// Our own send: the REST response replaces the pending echo (always,
    /// connected or not), then the gateway's MESSAGE_CREATE echo.
    pub fn sent(&mut self, s: &mut Store, mut m: Message, nonce: &str) -> Vec<Event> {
        m.nonce = Some(Value::String(nonce.to_owned()));
        self.remember(&m);
        let ch = m.channel_id;
        local::insert_sent(s, m.clone(), Some(nonce));
        let mut ev = vec![Event::MessagesChanged { channel: ch }, Event::ReadStateChanged { channel: ch }];
        ev.extend(self.gw(s, "MESSAGE_CREATE", serde_json::to_value(&m).unwrap_or_default()));
        ev
    }

    pub fn edit(&mut self, s: &mut Store, ch: Id, id: Id, content: &str) -> Vec<Event> {
        let mentions = parse_mentions(s, content);
        let Some(m) = self.message_mut(ch, id) else { return vec![] };
        if m.content == content {
            return vec![];
        }
        m.content = content.to_owned();
        m.edited_timestamp = Some(iso(crate::fmt::now_ms()));
        m.mentions = mentions;
        let d = json!({ "id": id, "channel_id": ch, "guild_id": m.guild_id, "content": m.content, "edited_timestamp": m.edited_timestamp, "mentions": m.mentions });
        self.stale_ast.push(id);
        self.gw(s, "MESSAGE_UPDATE", d)
    }

    pub fn delete(&mut self, s: &mut Store, ch: Id, id: Id) -> Vec<Event> {
        let Some(h) = self.history.get_mut(&ch) else { return vec![] };
        let Ok(i) = h.binary_search_by_key(&id, |m| m.id) else { return vec![] };
        let m = h.remove(i);
        self.gw(s, "MESSAGE_DELETE", json!({ "id": id, "channel_id": ch, "guild_id": m.guild_id }))
    }

    /// `user` adds or removes a reaction.
    pub fn react(&mut self, s: &mut Store, ch: Id, id: Id, user: Id, emoji: &Emoji, add: bool) -> Vec<Event> {
        let me = s.me.id;
        let same = |a: &Emoji| match (a.id, emoji.id) {
            (Some(x), Some(y)) => x == y,
            (None, None) => a.name == emoji.name,
            _ => false,
        };
        let Some(m) = self.message_mut(ch, id) else { return vec![] };
        let guild = m.guild_id;
        match m.reactions.iter().position(|r| same(&r.emoji)) {
            Some(i) => {
                let r = &mut m.reactions[i];
                if add {
                    if user == me && r.me {
                        return vec![];
                    }
                    r.count += 1;
                    r.me |= user == me;
                } else {
                    if user == me && !r.me {
                        return vec![];
                    }
                    r.count = r.count.saturating_sub(1);
                    if user == me {
                        r.me = false;
                    }
                    if r.count == 0 {
                        m.reactions.remove(i);
                    }
                }
            }
            None if add => m.reactions.push(Reaction { emoji: emoji.clone(), count: 1, me: user == me, ..Default::default() }),
            None => return vec![],
        }
        let t = if add { "MESSAGE_REACTION_ADD" } else { "MESSAGE_REACTION_REMOVE" };
        let e = json!({ "id": emoji.id, "name": emoji.name, "animated": emoji.animated });
        self.gw(s, t, json!({ "user_id": user, "channel_id": ch, "message_id": id, "guild_id": guild, "emoji": e, "type": 0 }))
    }

    pub fn pin(&mut self, s: &mut Store, ch: Id, id: Id, pinned: bool) -> Vec<Event> {
        let Some(m) = self.message_mut(ch, id) else { return vec![] };
        if m.pinned == pinned {
            return vec![];
        }
        m.pinned = pinned;
        let guild = m.guild_id;
        let mut ev = self.gw(s, "MESSAGE_UPDATE", json!({ "id": id, "channel_id": ch, "guild_id": guild, "pinned": pinned }));
        let last = self.pins(ch).first().map(|_| iso(crate::fmt::now_ms()));
        ev.extend(self.gw(s, "CHANNEL_PINS_UPDATE", json!({ "channel_id": ch, "guild_id": guild, "last_pin_timestamp": last })));
        ev
    }

    /// Forward `id` from `from` into `target` as `author` (a snapshot, as
    /// Discord's forward produces).
    pub fn forward(&mut self, s: &Store, from: Id, id: Id, target: Id, author: Id) -> Option<Message> {
        let src = self.message(from, id)?.clone();
        let mut m = self.compose(s, target, author, "");
        m.message_reference = Some(MessageReference { kind: 1, message_id: Some(id), channel_id: Some(from), guild_id: src.guild_id });
        m.message_snapshots = vec![MessageSnapshotWrap {
            message: MessageSnapshot {
                content: src.content.clone(),
                attachments: src.attachments.clone(),
                embeds: src.embeds.clone(),
                sticker_items: src.sticker_items.clone(),
                timestamp: Some(src.timestamp.clone()),
            },
        }];
        Some(m)
    }

    pub fn typing(&mut self, s: &mut Store, ch: Id, user: Id) -> Vec<Event> {
        let guild = s.channels.get(&ch).and_then(|c| c.guild_id);
        self.gw(s, "TYPING_START", json!({ "channel_id": ch, "user_id": user, "guild_id": guild, "timestamp": crate::fmt::now_ms() / 1000 }))
    }

    /// Mark read locally (`Client::ack` updates the store first).
    pub fn ack(&mut self, s: &mut Store, ch: Id, last: Id) -> Vec<Event> {
        let rs = s.read_states.entry(ch).or_default();
        if rs.last_message_id >= Some(last) && rs.mention_count == 0 {
            return vec![];
        }
        rs.last_message_id = rs.last_message_id.max(Some(last));
        rs.mention_count = 0;
        self.dirty = true;
        vec![Event::ReadStateChanged { channel: ch }]
    }

    // ---- presence, voice ----------------------------------------------------

    pub fn presence(&mut self, s: &mut Store, user: Id, status: Status, custom: Option<String>) -> Vec<Event> {
        let mut acts: Vec<Activity> = s.presences.get(&user).map(|p| p.activities.iter().filter(|a| a.kind != 4).cloned().collect()).unwrap_or_default();
        if let Some(c) = custom.filter(|c| !c.is_empty()) {
            acts.insert(0, Activity { name: "Custom Status".into(), kind: 4, state: Some(c), ..Default::default() });
        }
        let st = serde_json::to_value(status).unwrap_or(json!("online"));
        let mut ev = self.gw(s, "PRESENCE_UPDATE", json!({ "user": { "id": user }, "status": st, "activities": acts }));
        ev.extend(refresh_member_lists(s));
        ev
    }

    /// A voice state change. In DMs / group DMs this also runs the call:
    /// the first one in creates it (CALL_CREATE), a rung user joining stops
    /// their ringing (CALL_UPDATE) and the last one out ends it (CALL_DELETE),
    /// as Discord does.
    pub fn voice(&mut self, s: &mut Store, user: Id, guild: Option<Id>, channel: Option<Id>, mute: bool, deaf: bool) -> Vec<Event> {
        let before = s.voice_states.values().find_map(|m| m.get(&user)).and_then(|v| v.channel_id);
        let session = if user == s.me.id { "sandbox".to_owned() } else { format!("s{user}") };
        let mut ev = self.gw(s, "VOICE_STATE_UPDATE", json!({ "user_id": user, "guild_id": guild, "channel_id": channel, "session_id": session, "self_mute": mute, "self_deaf": deaf }));
        let private = |s: &Store, c: Id| s.channels.get(&c).is_some_and(|c| c.kind.is_private());
        if let Some(c) = channel.filter(|c| private(s, *c)) {
            match s.calls.get(&c) {
                None => {
                    let msg = self.next_id();
                    ev.extend(self.gw(s, "CALL_CREATE", json!({ "channel_id": c, "message_id": msg, "region": "sandbox", "ringing": [], "voice_states": [] })));
                }
                Some(call) if call.is_ringing(user) => {
                    let ringing: Vec<Id> = call.ringing.iter().copied().filter(|u| *u != user).collect();
                    ev.extend(self.call_update(s, c, ringing));
                }
                Some(_) => {}
            }
        }
        if let Some(b) = before.filter(|b| Some(*b) != channel && private(s, *b))
            && s.voice_members(b).is_empty()
            && s.calls.contains_key(&b)
        {
            ev.extend(self.gw(s, "CALL_DELETE", json!({ "channel_id": b })));
        }
        ev
    }

    fn call_update(&mut self, s: &mut Store, ch: Id, ringing: Vec<Id>) -> Vec<Event> {
        let (msg, region) = s.calls.get(&ch).map(|c| (c.message_id, c.region.clone())).unwrap_or_default();
        self.gw(s, "CALL_UPDATE", json!({ "channel_id": ch, "message_id": msg, "region": region, "ringing": ringing }))
    }

    /// `POST /channels/{id}/call/ring`: ring `users` (None = every recipient
    /// not in the call). Returns who is now rung; nothing without a call.
    pub fn call_ring(&mut self, s: &mut Store, ch: Id, users: Option<Vec<Id>>) -> (Vec<Id>, Vec<Event>) {
        let Some(call) = s.calls.get(&ch) else { return (vec![], vec![]) };
        let inside: Vec<Id> = s.voice_members(ch).iter().map(|v| v.user_id).collect();
        let me = s.me.id;
        let recipients = s.channels.get(&ch).map(|c| c.recipient_ids.clone()).unwrap_or_default();
        let rung: Vec<Id> = users.unwrap_or(recipients).into_iter().filter(|u| *u != me && !inside.contains(u)).collect();
        let mut ringing = call.ringing.clone();
        for u in &rung {
            if !ringing.contains(u) {
                ringing.push(*u);
            }
        }
        *self.ring_epoch.entry(ch).or_default() += 1;
        let ev = self.call_update(s, ch, ringing);
        (rung, ev)
    }

    /// `POST /channels/{id}/call/stop-ringing` (recorded), or the server's
    /// own ring timeout (`record` false).
    pub fn call_stop_ringing(&mut self, s: &mut Store, ch: Id, users: &[Id], record: bool) -> Vec<Event> {
        if record {
            self.stop_ringing_log.push((ch, users.to_vec()));
        }
        let Some(call) = s.calls.get(&ch) else { return vec![] };
        if !call.ringing.iter().any(|u| users.contains(u)) {
            return vec![];
        }
        let ringing: Vec<Id> = call.ringing.iter().copied().filter(|u| !users.contains(u)).collect();
        self.call_update(s, ch, ringing)
    }

    /// `caller` starts a call in `ch` and it rings everyone else (us too).
    /// Joining an existing call just rings us.
    pub fn call_incoming(&mut self, s: &mut Store, ch: Id, caller: Id) -> Vec<Event> {
        let me = s.me.id;
        let mut ringing: Vec<Id> = s.channels.get(&ch).map(|c| c.recipient_ids.iter().copied().filter(|u| *u != caller).collect()).unwrap_or_default();
        ringing.insert(0, me);
        *self.ring_epoch.entry(ch).or_default() += 1;
        let inside: Vec<Id> = s.voice_members(ch).iter().map(|v| v.user_id).collect();
        ringing.retain(|u| !inside.contains(u));
        if s.calls.contains_key(&ch) {
            let mut ev = if inside.contains(&caller) { vec![] } else { self.voice(s, caller, None, Some(ch), false, false) };
            let mut r = s.calls.get(&ch).map(|c| c.ringing.clone()).unwrap_or_default();
            for u in ringing {
                if !r.contains(&u) {
                    r.push(u);
                }
            }
            ev.extend(self.call_update(s, ch, r));
            return ev;
        }
        let msg = self.next_id();
        let vs = json!({ "user_id": caller, "channel_id": ch, "session_id": format!("s{caller}"), "self_mute": false, "self_deaf": false });
        self.gw(s, "CALL_CREATE", json!({ "channel_id": ch, "message_id": msg, "region": "sandbox", "ringing": ringing, "voice_states": [vs] }))
    }

    /// Everyone but us leaves the call in `ch` (it ends if we're not in it).
    pub fn call_hangup(&mut self, s: &mut Store, ch: Id) -> Vec<Event> {
        let me = s.me.id;
        let others: Vec<Id> = s.voice_members(ch).iter().map(|v| v.user_id).filter(|u| *u != me).collect();
        let mut ev = vec![];
        for u in others {
            ev.extend(self.voice(s, u, None, None, false, false));
        }
        // Rung, nobody left to ring for.
        if s.voice_members(ch).is_empty() && s.calls.contains_key(&ch) {
            ev.extend(self.gw(s, "CALL_DELETE", json!({ "channel_id": ch })));
        }
        ev
    }

    // ---- structure: guilds, channels, users, DMs, threads ---------------------

    pub fn create_guild(&mut self, s: &mut Store, name: &str) -> (Id, Vec<Event>) {
        let id = self.next_id();
        let me = s.me.id;
        let everyone = Role { id, name: "@everyone".into(), permissions: crate::demo::everyone_perms(), ..Default::default() };
        let cat = Id(id.0 + 1);
        let general = Id(id.0 + 2);
        let voice = Id(id.0 + 3);
        self.next_id = self.next_id.max(id.0 + 3);
        let ch = |cid: Id, kind: ChannelKind, name: &str, parent: Option<Id>, pos: i32| Channel { id: cid, kind, guild_id: Some(id), name: Some(name.into()), parent_id: parent, position: pos, ..Default::default() };
        let channels = vec![ch(cat, ChannelKind::Category, "Text Channels", None, 0), ch(general, ChannelKind::Text, "general", Some(cat), 0), ch(voice, ChannelKind::Voice, "General", None, 1)];
        // Us plus a handful of the existing fake users.
        let mut users: Vec<Id> = s.users.keys().copied().filter(|u| *u != me && !s.users[u].bot).collect();
        users.sort();
        users.truncate(6);
        let mut members = vec![json!({ "user": s.me, "roles": [], "joined_at": iso(crate::fmt::now_ms()) })];
        for u in &users {
            members.push(json!({ "user": s.users[u], "roles": [], "joined_at": iso(crate::fmt::now_ms() - 3_600_000) }));
        }
        let g = Guild { id, name: name.into(), owner_id: me, roles: vec![everyone], system_channel_id: Some(general), member_count: Some(members.len() as u32), ..Default::default() };
        let mut d = serde_json::to_value(&g).unwrap_or_default();
        d["channels"] = serde_json::to_value(&channels).unwrap_or_default();
        d["members"] = Value::Array(members);
        let mut ev = self.gw(s, "GUILD_CREATE", d);
        self.history.entry(general).or_default();
        ev.extend(refresh_member_lists(s));
        (id, ev)
    }

    pub fn create_channel(&mut self, s: &mut Store, guild: Id, name: &str, kind: ChannelKind, parent: Option<Id>) -> (Id, Vec<Event>) {
        let id = self.next_id();
        let pos = s.guild_channels.get(&guild).map(|v| v.len() as i32).unwrap_or(0);
        let parent = parent.or_else(|| {
            // The first category holding channels of this sort, else none.
            let cats = s.guild_channels.get(&guild)?;
            cats.iter().copied().find(|c| {
                s.channels.get(c).is_some_and(|x| x.kind == ChannelKind::Category)
                    && s.channels.values().any(|x| x.parent_id == Some(*c) && x.kind.is_voice() == kind.is_voice())
            })
        });
        let c = Channel { id, kind, guild_id: Some(guild), name: Some(name.into()), parent_id: parent, position: pos, ..Default::default() };
        let ev = self.gw(s, "CHANNEL_CREATE", serde_json::to_value(&c).unwrap_or_default());
        self.history.entry(id).or_default();
        (id, ev)
    }

    /// A new fake user: member of every guild we are in, online, a friend.
    pub fn create_user(&mut self, s: &mut Store, name: &str) -> (Id, Vec<Event>) {
        let id = self.next_user_id(s);
        let uname: String = name.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.').collect();
        let u = User { id, username: if uname.is_empty() { format!("user{id}") } else { uname }, global_name: Some(name.into()), discriminator: Some("0".into()), avatar: (id.0 % 2 == 0).then(|| format!("sandbox{id}")), ..Default::default() };
        let me = s.me.id;
        let guilds: Vec<Id> = s.members.iter().filter(|(_, m)| m.contains_key(&me)).map(|(g, _)| *g).collect();
        let mut ev = vec![];
        for g in guilds {
            ev.extend(self.gw(s, "GUILD_MEMBER_ADD", json!({ "guild_id": g, "user": u, "roles": [], "joined_at": iso(crate::fmt::now_ms()) })));
        }
        if s.users.get(&id).is_none() {
            s.users.insert(id, u.clone());
        }
        ev.extend(self.gw(s, "RELATIONSHIP_ADD", json!({ "id": id, "type": 1, "user": u })));
        ev.extend(self.presence(s, id, Status::Online, None));
        (id, ev)
    }

    /// The DM (one recipient) or group DM with `users`, created if needed.
    pub fn dm(&mut self, s: &mut Store, users: &[Id]) -> (Id, Vec<Event>) {
        if let [one] = users
            && let Some(c) = s.private_channels.iter().copied().find(|c| s.channels.get(c).is_some_and(|ch| ch.kind == ChannelKind::Dm && ch.recipient_ids == [*one]))
        {
            return (c, vec![]);
        }
        let id = self.next_id();
        let kind = if users.len() == 1 { ChannelKind::Dm } else { ChannelKind::GroupDm };
        let recipients: Vec<Value> = users.iter().map(|u| serde_json::to_value(s.users.get(u).cloned().unwrap_or(User { id: *u, ..Default::default() })).unwrap_or_default()).collect();
        let mut d = json!({ "id": id, "type": kind.as_u8(), "recipients": recipients, "last_message_id": null });
        if kind == ChannelKind::GroupDm {
            d["owner_id"] = json!(s.me.id);
        }
        let ev = self.gw(s, "CHANNEL_CREATE", d);
        self.history.entry(id).or_default();
        // Live's open_dm leaves an empty window to load; a brand-new DM has
        // nothing, so start with an empty (complete) window.
        s.messages.entry(id).or_default();
        (id, ev)
    }

    /// A thread under `parent` (a forum post when `parent` is a forum),
    /// opened by `owner` with `first` as its opening message.
    pub fn create_thread(&mut self, s: &mut Store, parent: Id, title: &str, owner: Id, first: &str) -> (Id, Vec<Event>) {
        let id = self.next_id();
        let guild = s.channels.get(&parent).and_then(|c| c.guild_id);
        let forum = s.channels.get(&parent).is_some_and(|c| matches!(c.kind, ChannelKind::Forum | ChannelKind::Media));
        let tags: Vec<Id> = if forum { s.channels.get(&parent).and_then(|c| c.available_tags.first()).map(|t| vec![t.id]).unwrap_or_default() } else { vec![] };
        let c = Channel {
            id,
            kind: ChannelKind::PublicThread,
            guild_id: guild,
            name: Some(title.into()),
            parent_id: Some(parent),
            owner_id: Some(owner),
            thread_metadata: Some(ThreadMetadata::default()),
            message_count: Some(0),
            applied_tags: tags,
            ..Default::default()
        };
        let mut ev = self.gw(s, "THREAD_CREATE", serde_json::to_value(&c).unwrap_or_default());
        self.history.entry(id).or_default();
        s.messages.entry(id).or_default();
        if !first.is_empty() {
            // The opening message's id is the thread's id, as on Discord.
            let mut m = build_message(s, id, id, owner, first);
            m.id = id;
            ev.extend(self.post(s, m));
        }
        (id, ev)
    }
}

pub fn build_message(s: &Store, id: Id, ch: Id, author: Id, content: &str) -> Message {
    let guild = s.channels.get(&ch).and_then(|c| c.guild_id);
    Message {
        id,
        channel_id: ch,
        guild_id: guild,
        author: s.users.get(&author).cloned().unwrap_or(User { id: author, username: format!("user{author}"), ..Default::default() }),
        content: content.to_owned(),
        timestamp: iso(id.timestamp_ms() as i64),
        mentions: parse_mentions(s, content),
        mention_everyone: content.contains("@everyone") || content.contains("@here"),
        ..Default::default()
    }
}

/// Users mentioned as `<@id>` / `<@!id>`.
pub fn parse_mentions(s: &Store, content: &str) -> Vec<User> {
    let mut out: Vec<User> = vec![];
    let mut rest = content;
    while let Some(i) = rest.find("<@") {
        rest = &rest[i + 2..];
        let digits: String = rest.trim_start_matches('!').chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>()
            && let Some(u) = s.users.get(&Id(n))
            && !out.iter().any(|x| x.id == u.id)
        {
            out.push(u.clone());
        }
    }
    out
}

fn default_bio(u: &User) -> String {
    let lines = [
        "Testing corvid in the sandbox. Nothing here is real.",
        "**Professional** button presser. Ask me about `cargo test`.",
        "I live in the debug sandbox. Say hi!",
        "Mocha enjoyer. ||secret: still on latte during the day||",
    ];
    lines[(u.id.0 % lines.len() as u64) as usize].to_owned()
}

/// Recompute the lazy member lists (Live gets GUILD_MEMBER_LIST_UPDATE).
pub fn refresh_member_lists(s: &mut Store) -> Vec<Event> {
    let gs: Vec<Id> = s.guilds.keys().copied().filter(|g| s.members.contains_key(g)).collect();
    let mut ev = vec![];
    for g in gs {
        let l = crate::demo::member_list(s, g);
        if s.member_lists.get(&g).map(|o| &o.items) != Some(&l.items) {
            s.member_lists.insert(g, l);
            ev.push(Event::MemberListChanged { guild: g });
        }
    }
    ev
}
