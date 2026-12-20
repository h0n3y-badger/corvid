//! The UI's single door to Discord: either the live `corvid_discord::Client`
//! or the debug sandbox (`--debug` / `--demo`). Every action is
//! fire-and-forget from the UI's point of view; results arrive as store
//! changes + `Event`s (errors as `Event::Error`). Sandbox actions go to a
//! fake server (`crate::sandbox`) that answers with gateway-shaped events
//! through corvid-discord's real dispatcher; nothing touches the network.
// SPDX-License-Identifier: MIT

use crate::sandbox::Sandbox;
use corvid_discord::markdown::Block;
use corvid_discord::model::*;
use corvid_discord::{Client, Event, ForumPage, SendMessage, Store};
use gpui::{App, AppContext};
use parking_lot::RwLock;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

pub enum Kind {
    Live(Client),
    /// The offline debug sandbox.
    Demo(Rc<Sandbox>),
}

pub struct Backend {
    pub kind: Kind,
    store: Arc<RwLock<Store>>,
    /// Events produced on our side (sandbox actions, UI errors). The pump
    /// reads these alongside the client's receiver.
    pub local_tx: async_channel::Sender<Event>,
    pub data_dir: PathBuf,
    /// Sandbox only: hand-built markdown ASTs for seed messages (the real
    /// parser is still a fallback upstream), keyed by message id.
    pub demo_ast: Rc<RefCell<HashMap<Id, Vec<Block>>>>,
    /// MessageLogger: message ids already recorded as seen this session.
    seen: RefCell<std::collections::HashSet<Id>>,
}

pub type BackendRc = Rc<Backend>;

/// A result callback for request/response style calls.
pub type Then<T> = Box<dyn FnOnce(Result<T, String>, &mut App)>;

impl Backend {
    pub fn live(client: Client, data_dir: PathBuf) -> (Self, async_channel::Receiver<Event>) {
        let (tx, rx) = async_channel::unbounded();
        let store = client.store().clone();
        (
            Backend {
                kind: Kind::Live(client),
                store,
                local_tx: tx,
                data_dir,
                demo_ast: Rc::default(),
                seen: RefCell::default(),
            },
            rx,
        )
    }

    /// The offline sandbox, from a seeded or restored world.
    pub fn sandbox(world: crate::sandbox::World, opts: Option<crate::sandbox::Options>, data_dir: PathBuf) -> (Self, async_channel::Receiver<Event>) {
        corvid_discord::offline::enter();
        let (tx, rx) = async_channel::unbounded();
        let store = Arc::new(RwLock::new(world.store));
        let ast = Rc::new(RefCell::new(world.ast));
        let sb = Rc::new(Sandbox::new(world.server, store.clone(), tx.clone(), ast.clone(), opts));
        (Backend { kind: Kind::Demo(sb), store, local_tx: tx, data_dir, demo_ast: ast, seen: RefCell::default() }, rx)
    }

    /// The sandbox at its seed state, in memory only (tests).
    #[cfg(test)]
    pub fn demo(data_dir: PathBuf) -> (Self, async_channel::Receiver<Event>) {
        Self::sandbox(crate::sandbox::World::seed(), None, data_dir)
    }

    pub fn store(&self) -> &Arc<RwLock<Store>> {
        &self.store
    }

    pub fn is_demo(&self) -> bool {
        matches!(self.kind, Kind::Demo(_))
    }

    pub fn client(&self) -> Option<&Client> {
        match &self.kind {
            Kind::Live(c) => Some(c),
            Kind::Demo(_) => None,
        }
    }

    pub fn sandbox_ref(&self) -> Option<&Rc<Sandbox>> {
        match &self.kind {
            Kind::Demo(s) => Some(s),
            Kind::Live(_) => None,
        }
    }

    /// The sandbox, with the MessageLogger setting applied to its dispatcher.
    fn sb(&self, cx: &App) -> Option<&Rc<Sandbox>> {
        let sb = self.sandbox_ref()?;
        sb.set_log_deletes(cx.global::<crate::settings::UiSettings>().message_logger);
        Some(sb)
    }

    pub(crate) fn emit(&self, ev: Event) {
        let _ = self.local_tx.try_send(ev);
    }

    pub fn error(&self, msg: impl Into<String>) {
        self.emit(Event::Error(msg.into()));
    }

    /// Run a live client call; report failures as Event::Error.
    fn call<F, Fut, T>(&self, cx: &mut App, what: &'static str, f: F)
    where
        F: FnOnce(Client) -> Fut + 'static,
        Fut: std::future::Future<Output = corvid_discord::Result<T>> + 'static,
        T: 'static,
    {
        let Some(client) = self.client().cloned() else { return };
        let tx = self.local_tx.clone();
        cx.spawn(async move |_| {
            if let Err(e) = f(client).await {
                let _ = tx.send(Event::Error(format!("{what}: {e}"))).await;
            }
        })
        .detach();
    }

    /// A live request whose result goes to `then` on the UI thread.
    fn fetch<F, Fut, T>(&self, cx: &mut App, f: F, then: Then<T>)
    where
        F: FnOnce(Client) -> Fut + 'static,
        Fut: std::future::Future<Output = corvid_discord::Result<T>> + 'static,
        T: 'static,
    {
        let Some(client) = self.client().cloned() else { return };
        cx.spawn(async move |cx| {
            let r = f(client).await.map_err(|e| e.to_string());
            let _ = cx.update(|cx| then(r, cx));
        })
        .detach();
    }

    // ---- messages -------------------------------------------------------

    pub fn is_detached_opt(&self, channel: Option<Id>) -> bool {
        channel.is_some_and(|c| self.is_detached(c))
    }

    /// The loaded window stops short of the newest messages.
    pub fn is_detached(&self, channel: Id) -> bool {
        self.store.read().messages.get(&channel).is_some_and(|w| w.has_more_after)
    }

    /// Mark a window as loading (as `Client::load_*` do first).
    fn set_loading(&self, channel: Id) {
        self.store.write().messages.entry(channel).or_default().loading = true;
        self.emit(Event::MessagesChanged { channel });
    }

    /// Scrolled to the bottom of a detached window: the next page of newer
    /// messages.
    pub fn load_newer(&self, cx: &mut App, channel: Id) {
        let after = {
            let s = self.store.read();
            let Some(w) = s.messages.get(&channel) else { return };
            if w.loading || !w.has_more_after {
                return;
            }
            w.messages.iter().rev().find(|m| !m.local.pending && !m.local.failed).map(|m| m.id)
        };
        let Some(after) = after else { return };
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Loading messages", move |c| async move { c.load_newer(channel, after, 50).await }),
            Kind::Demo(sb) => {
                self.set_loading(channel);
                sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.load_after(s, channel, after)));
            }
        }
    }

    /// "Jump to present": reload the newest page (replaces a detached window).
    pub fn jump_to_present(&self, cx: &mut App, channel: Id) {
        if !self.is_detached(channel) {
            return;
        }
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Loading messages", move |c| async move { c.load_messages(channel, None, 50).await }),
            Kind::Demo(sb) => {
                self.set_loading(channel);
                sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.load_latest(s, channel)));
            }
        }
    }

    pub fn load_messages(&self, cx: &mut App, channel: Id, before: Option<Id>) {
        {
            let s = self.store.read();
            if s.messages.get(&channel).is_some_and(|m| m.loading) {
                return;
            }
        }
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Loading messages", move |c| async move { c.load_messages(channel, before, 50).await }),
            Kind::Demo(sb) => {
                self.set_loading(channel);
                sb.later(cx, sb.latency(), move |sb, _| {
                    sb.act(|srv, s| match before {
                        Some(b) => srv.load_before(s, channel, b),
                        None => srv.load_latest(s, channel),
                    })
                });
            }
        }
    }

    /// Make sure a channel has its newest messages loaded.
    pub fn ensure_messages(&self, cx: &mut App, channel: Id) {
        let need = {
            let s = self.store.read();
            !s.messages.contains_key(&channel)
        };
        if !need {
            return;
        }
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Loading messages", move |c| async move { c.load_messages(channel, None, 50).await }),
            Kind::Demo(sb) => {
                self.set_loading(channel);
                sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.load_latest(s, channel)));
            }
        }
    }

    pub fn load_around(&self, cx: &mut App, channel: Id, message: Id) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Jumping to message", move |c| async move { c.load_around(channel, message).await }),
            Kind::Demo(sb) => sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.load_around(s, channel, message))),
        }
    }

    /// The mod layer's send path: ClearURLs, FakeNitro, AnonymiseFileNames.
    fn outgoing(&self, cx: &App, channel: Id, content: &str) -> String {
        let st = cx.global::<crate::settings::UiSettings>();
        let mut text = content.to_owned();
        if st.clear_urls {
            text = corvid_mods::clear_urls::clean_text(&text, &corvid_mods::clear_urls::Matcher::from_setting(&st.clear_urls_extra));
        }
        let s = self.store.read();
        corvid_mods::fake_nitro::rewrite_outgoing(&text, &s, channel, &st.fake_nitro).0
    }

    pub fn send(&self, cx: &mut App, channel: Id, mut msg: SendMessage) {
        msg.content = self.outgoing(cx, channel, &msg.content);
        if let Some(method) = cx.global::<crate::settings::UiSettings>().anonymise_file_names.clone() {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
            for u in &mut msg.uploads {
                u.filename = corvid_mods::anonymise::rename(&u.filename, &method, now);
            }
        }
        match &self.kind {
            Kind::Live(_) => {
                // Viewing older messages (jumped to a search result): back to
                // the present first, so the sent message shows up.
                let detached = self.is_detached(channel);
                self.call(cx, "Sending", move |c| async move {
                    if detached {
                        let _ = c.load_messages(channel, None, 50).await;
                    }
                    c.send_message(channel, msg).await
                })
            }
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx) {
                    sb.send(cx, channel, msg);
                }
            }
        }
    }

    /// Re-send a failed message (content only; a failed upload's files are gone).
    pub fn retry(&self, cx: &mut App, channel: Id, message: Id) {
        let m = {
            let s = self.store.read();
            s.messages.get(&channel).and_then(|c| c.messages.iter().find(|m| m.id == message)).cloned()
        };
        let Some(m) = m else { return };
        self.discard_local(channel, message);
        let reply_to = m.message_reference.as_ref().filter(|r| r.kind == 0).and_then(|r| r.message_id);
        self.send(cx, channel, SendMessage { content: m.content.replace("/fail", ""), reply_to, reply_ping: true, ..Default::default() });
    }

    /// Drop a failed (or stuck pending) local echo.
    pub fn discard_local(&self, channel: Id, message: Id) {
        match &self.kind {
            Kind::Live(c) => c.discard_local(channel, message),
            Kind::Demo(_) => {
                if let Some(c) = self.store.write().messages.get_mut(&channel) {
                    c.messages.retain(|m| !(m.id == message && (m.local.failed || m.local.pending)));
                }
                self.emit(Event::MessagesChanged { channel });
            }
        }
    }

    pub fn edit(&self, cx: &mut App, channel: Id, message: Id, content: String) {
        let content = self.outgoing(cx, channel, &content);
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Editing", move |c| async move { c.edit_message(channel, message, content).await }),
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx) {
                    sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.edit(s, channel, message, &content)));
                }
            }
        }
    }

    pub fn delete(&self, cx: &mut App, channel: Id, message: Id) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Deleting", move |c| async move { c.delete_message(channel, message).await }),
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx) {
                    sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.delete(s, channel, message)));
                }
            }
        }
    }

    /// Toggle our reaction. `emoji`: unicode, or "name:id".
    pub fn toggle_reaction(&self, cx: &mut App, channel: Id, message: Id, emoji: Emoji) {
        let key = emoji_key(&emoji);
        let me_reacted = {
            let s = self.store.read();
            s.messages
                .get(&channel)
                .and_then(|c| c.messages.iter().find(|m| m.id == message))
                .and_then(|m| m.reactions.iter().find(|r| emoji_key(&r.emoji) == key))
                .is_some_and(|r| r.me)
        };
        match &self.kind {
            Kind::Live(_) => {
                if me_reacted {
                    self.call(cx, "Reacting", move |c| async move { c.remove_reaction(channel, message, &key).await })
                } else {
                    self.call(cx, "Reacting", move |c| async move { c.add_reaction(channel, message, &key).await })
                }
            }
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx) {
                    sb.later(cx, sb.latency(), move |sb, _| {
                        sb.act(|srv, s| {
                            let me = s.me.id;
                            srv.react(s, channel, message, me, &emoji, !me_reacted)
                        })
                    });
                }
            }
        }
    }

    pub fn pin(&self, cx: &mut App, channel: Id, message: Id, pinned: bool) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Pinning", move |c| async move { c.pin(channel, message, pinned).await }),
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx) {
                    sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.pin(s, channel, message, pinned)));
                }
            }
        }
    }

    /// The channel's pinned messages, newest first.
    pub fn pinned_messages(&self, cx: &mut App, channel: Id, then: Then<Vec<Message>>) {
        match &self.kind {
            Kind::Live(_) => self.fetch(cx, move |c| async move { c.pinned_messages(channel).await }, then),
            Kind::Demo(sb) => sb.later(cx, sb.latency(), move |sb, cx| {
                let r = sb.run(|srv, _| (srv.pins(channel), vec![]));
                then(Ok(r), cx)
            }),
        }
    }

    /// Message search (guild-wide, or in one DM channel), newest first.
    pub fn search(&self, cx: &mut App, guild: Option<Id>, channel: Option<Id>, query: String, then: Then<Vec<Message>>) {
        match &self.kind {
            Kind::Live(_) => self.fetch(cx, move |c| async move { c.search(guild, channel, &query, 0).await }, then),
            Kind::Demo(sb) => sb.later(cx, sb.latency(), move |sb, cx| {
                let r = sb.run(|srv, s| (srv.search(s, guild, channel, &query), vec![]));
                then(Ok(r), cx)
            }),
        }
    }

    /// One page of a forum's posts.
    pub fn forum_posts(&self, cx: &mut App, channel: Id, offset: u32, then: Then<ForumPage>) {
        match &self.kind {
            Kind::Live(_) => self.fetch(cx, move |c| async move { c.forum_posts(channel, offset).await }, then),
            Kind::Demo(sb) => sb.later(cx, sb.latency(), move |sb, cx| {
                let r = sb.run(|srv, s| {
                    let mut p = srv.forum(s, channel);
                    p.posts = p.posts.into_iter().skip(offset as usize).collect();
                    (p, vec![])
                });
                then(Ok(r), cx)
            }),
        }
    }

    /// `/users/{id}/profile` (JSON, as Discord returns it).
    pub fn user_profile(&self, cx: &mut App, user: Id, guild: Option<Id>, then: Then<serde_json::Value>) {
        match &self.kind {
            Kind::Live(_) => self.fetch(cx, move |c| async move { c.user_profile(user, guild).await }, then),
            Kind::Demo(sb) => sb.later(cx, sb.latency(), move |sb, cx| {
                let r = sb.run(|srv, s| (srv.profile(s, user, guild), vec![]));
                then(Ok(r), cx)
            }),
        }
    }

    /// Forward `message` to each target (with an optional comment).
    /// `then` gets the last error, if any.
    pub fn forward(&self, cx: &mut App, targets: Vec<Id>, channel: Id, message: Id, comment: Option<String>, then: Then<()>) {
        match &self.kind {
            Kind::Live(_) => self.fetch(
                cx,
                move |c| async move {
                    let mut res = Ok(());
                    for t in targets {
                        if let Err(e) = c.forward_message(t, channel, message, comment.clone()).await {
                            res = Err(e);
                        }
                    }
                    res
                },
                then,
            ),
            Kind::Demo(_) => {
                let Some(sb) = self.sb(cx).cloned() else { return };
                sb.later(cx, sb.latency(), move |sb, cx| {
                    let mut err = None;
                    for t in &targets {
                        let ok = sb.run(|srv, s| {
                            let me = s.me.id;
                            match srv.forward(s, channel, message, *t, me) {
                                Some(m) => (true, srv.post(s, m)),
                                None => (false, vec![]),
                            }
                        });
                        if !ok {
                            err = Some("That message no longer exists".to_owned());
                        }
                    }
                    if let Some(c) = comment.filter(|c| !c.trim().is_empty()) {
                        for t in targets {
                            sb.send(cx, t, SendMessage { content: c.clone(), reply_ping: true, ..Default::default() });
                        }
                    }
                    then(err.map_or(Ok(()), Err), cx)
                });
            }
        }
    }

    /// Ring the other side of a DM / group DM call.
    pub fn ring(&self, cx: &mut App, channel: Id) {
        self.ring_users(cx, channel, None);
    }

    /// Ring some recipients of a DM / group DM call (None = everyone not in
    /// it). The call must exist (we joined it first).
    pub fn ring_users(&self, cx: &mut App, channel: Id, users: Option<Vec<Id>>) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Calling", move |c| async move { c.ring_users(channel, users).await }),
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx).cloned() {
                    sb.later(cx, sb.latency(), move |sb, cx| sb.ring(cx, channel, users));
                }
            }
        }
    }

    /// Stop ringing `users` (our own id: decline an incoming call).
    pub fn stop_ringing(&self, cx: &mut App, channel: Id, users: Vec<Id>) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Declining call", move |c| async move { c.stop_ringing(channel, users).await }),
            Kind::Demo(_) => {
                if let Some(sb) = self.sb(cx) {
                    sb.later(cx, sb.latency(), move |sb, _| sb.act(|srv, s| srv.call_stop_ringing(s, channel, &users, true)));
                }
            }
        }
    }

    pub fn start_typing(&self, cx: &mut App, channel: Id) {
        if let Kind::Live(_) = self.kind {
            self.call(cx, "Typing", move |c| async move { c.start_typing(channel).await })
        }
    }

    /// MessageLogger "seen" policy: call with the ids of message rows that
    /// were actually rendered. Each id is recorded once per session; the
    /// write happens on a background thread.
    pub fn mark_seen(&self, cx: &App, channel: Id, ids: &[Id]) {
        let Some(log) = crate::app::message_log_if_open() else { return };
        let fresh: Vec<Id> = {
            let mut seen = self.seen.borrow_mut();
            ids.iter().copied().filter(|id| seen.insert(*id)).collect()
        };
        if fresh.is_empty() {
            return;
        }
        let msgs: Vec<corvid_discord::model::Message> = {
            let s = self.store.read();
            let Some(w) = s.messages.get(&channel) else { return };
            w.messages
                .iter()
                .filter(|m| fresh.contains(&m.id) && !m.local.pending && !m.local.failed && m.local.deleted_at.is_none())
                .cloned()
                .collect()
        };
        cx.background_spawn(async move { log.seen(&msgs.iter().collect::<Vec<_>>()) }).detach();
    }

    /// MessageLogger "Remove Message History": a logged delete disappears,
    /// an edited message keeps only its current text. Forgotten on disk too.
    pub fn remove_history(&self, cx: &App, channel: Id, message: Id) {
        {
            let mut s = self.store.write();
            s.logged_deletes.remove(&message);
            if let Some(w) = s.messages.get_mut(&channel)
                && let Some(pos) = w.messages.iter().position(|m| m.id == message)
            {
                if w.messages[pos].local.deleted_at.is_some() {
                    w.messages.remove(pos);
                } else {
                    w.messages[pos].local.edits.clear();
                }
            }
        }
        if let Some(log) = crate::app::message_log_if_open() {
            cx.background_spawn(async move { log.remove(channel, message) }).detach();
        }
        self.emit(Event::MessagesChanged { channel });
    }

    pub fn ack(&self, cx: &mut App, channel: Id) {
        let last = {
            let s = self.store.read();
            let Some(c) = s.channels.get(&channel) else { return };
            let Some(last) = c.last_message_id else { return };
            let rs = s.read_states.get(&channel);
            if rs.is_some_and(|r| r.last_message_id >= Some(last) && r.mention_count == 0) {
                return;
            }
            last
        };
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Marking read", move |c| async move { c.ack(channel, last).await }),
            Kind::Demo(sb) => sb.act(|srv, s| srv.ack(s, channel, last)),
        }
    }

    pub fn ack_guild(&self, cx: &mut App, guild: Id) {
        let chans: Vec<Id> = self.store.read().guild_channels.get(&guild).cloned().unwrap_or_default();
        for c in chans {
            self.ack(cx, c);
        }
    }

    // ---- channels / guilds ---------------------------------------------

    pub fn focus_channel(&self, guild: Option<Id>, channel: Id) {
        match &self.kind {
            Kind::Live(c) => c.focus_channel(guild, channel),
            Kind::Demo(sb) => sb.srv.borrow_mut().set_focused(Some(channel)),
        }
    }

    pub fn member_list_range(&self, guild: Id, channel: Id, start: u32) {
        if let Some(c) = self.client() {
            c.member_list_range(guild, channel, start);
        }
    }

    pub fn request_members(&self, guild: Id, users: Vec<Id>) {
        if let Some(c) = self.client() {
            if !users.is_empty() {
                c.request_members(guild, users);
            }
        }
    }

    /// Open the DM with `user` and call `then` with its channel id.
    pub fn open_dm(&self, cx: &mut App, user: Id, then: impl FnOnce(Id, &mut App) + 'static) {
        let existing = {
            let s = self.store.read();
            s.private_channels.iter().copied().find(|c| {
                s.channels.get(c).is_some_and(|ch| ch.kind == ChannelKind::Dm && ch.recipient_ids == [user])
            })
        };
        if let Some(c) = existing {
            then(c, cx);
            return;
        }
        match &self.kind {
            Kind::Live(client) => {
                let client = client.clone();
                let tx = self.local_tx.clone();
                cx.spawn(async move |cx| match client.open_dm(user).await {
                    Ok(ch) => {
                        let _ = cx.update(|cx| then(ch, cx));
                    }
                    Err(e) => {
                        let _ = tx.send(Event::Error(format!("Opening DM: {e}"))).await;
                    }
                })
                .detach();
            }
            Kind::Demo(sb) => {
                let id = sb.run(|srv, s| srv.dm(s, &[user]));
                then(id, cx);
            }
        }
    }

    pub fn set_guild_muted(&self, cx: &mut App, guild: Id, muted: bool) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Muting", move |c| async move { c.set_guild_muted(guild, muted).await }),
            Kind::Demo(sb) => {
                self.store.write().guild_settings.entry(guild).or_default().muted = muted;
                sb.touch();
                self.emit(Event::SettingsChanged);
            }
        }
    }

    pub fn set_channel_muted(&self, cx: &mut App, channel: Id, muted: bool) {
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Muting", move |c| async move { c.set_channel_muted(channel, muted).await }),
            Kind::Demo(sb) => {
                {
                    let mut s = self.store.write();
                    let g = s.channels.get(&channel).and_then(|c| c.guild_id).unwrap_or(Id(0));
                    let set = &mut s.guild_settings.entry(g).or_default().muted_channels;
                    if muted {
                        set.insert(channel);
                    } else {
                        set.remove(&channel);
                    }
                }
                sb.touch();
                self.emit(Event::SettingsChanged);
            }
        }
    }

    pub fn set_category_collapsed(&self, cx: &mut App, guild: Id, category: Id, collapsed: bool) {
        // Local first, so the sidebar reacts instantly in both modes.
        {
            let mut s = self.store.write();
            let set = &mut s.guild_settings.entry(guild).or_default().collapsed_channels;
            if collapsed {
                set.insert(category);
            } else {
                set.remove(&category);
            }
        }
        self.emit(Event::SettingsChanged);
        match &self.kind {
            Kind::Live(_) => self.call(cx, "Collapsing", move |c| async move { c.set_category_collapsed(guild, category, collapsed).await }),
            Kind::Demo(sb) => sb.touch(),
        }
    }

    pub fn set_status(&self, status: Status) {
        match &self.kind {
            Kind::Live(c) => c.set_status(status),
            Kind::Demo(sb) => {
                {
                    let mut s = self.store.write();
                    s.status = status;
                    let me = s.me.id;
                    s.presences.entry(me).or_default().status = status;
                }
                sb.touch();
                self.emit(Event::SettingsChanged);
            }
        }
    }

    pub fn set_voice_state(&self, guild: Option<Id>, channel: Option<Id>, mute: bool, deaf: bool) {
        match &self.kind {
            Kind::Live(c) => c.set_voice_state(guild, channel, mute, deaf),
            Kind::Demo(sb) => sb.act(|srv, s| {
                let me = s.me.id;
                srv.voice(s, me, guild, channel, mute, deaf)
            }),
        }
    }

    /// Sandbox: we left the voice channel / call `channel` (the fake other
    /// side of a 1:1 DM call hangs up too). Nothing in Live.
    pub fn left_voice(&self, cx: &mut App, channel: Id) {
        if let Kind::Demo(sb) = &self.kind {
            sb.left_call(cx, channel);
        }
    }

    pub fn logout(&self, cx: &mut App) {
        if let Kind::Live(c) = &self.kind {
            c.shutdown();
            let dir = self.data_dir.clone();
            cx.background_spawn(async move {
                if let Err(e) = corvid_discord::auth::delete_token(&dir).await {
                    log::warn!("delete token: {e}");
                }
            })
            .detach();
        }
    }
}

/// The reaction key Discord's REST wants: unicode, or "name:id".
pub fn emoji_key(e: &Emoji) -> String {
    match e.id {
        Some(id) => format!("{}:{id}", e.name.as_deref().unwrap_or("_")),
        None => e.name.clone().unwrap_or_default(),
    }
}
