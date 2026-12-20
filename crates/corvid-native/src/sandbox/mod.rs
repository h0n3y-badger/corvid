//! The offline debug sandbox (`corvid-native --debug`, also `--demo`): a fake
//! Discord with servers, channels, users and thousands of messages, where
//! every feature can be tried without any contact with Discord.
//!
//! - [`server::Server`] is the fake server: full histories, ids, and every
//!   server-side effect, delivered as gateway payloads through
//!   corvid-discord's real dispatcher (`corvid_discord::local`).
//! - [`chatter`] simulates other users (posts, typing, reactions, edits,
//!   deletes, presence, mentions) at a configurable rate.
//! - [`script`] is the command language shared by the debug panel (F12), the
//!   control socket (`<sandbox dir>/control.sock`) and `--debug-script`.
//! - [`persist`] saves the world to the sandbox dir and restores it.
//!
//! Hard rules: no `corvid_discord::Client`, no network, no token store, no
//! real profile dir (`corvid_discord::offline` enforces the first three for
//! the whole process; the sandbox dir is separate from `~/.config/corvid`).
// SPDX-License-Identifier: MIT

pub mod blobs;
pub mod chatter;
pub mod life;
pub mod persist;
pub mod script;
pub mod seed;
pub mod server;
#[cfg(test)]
mod tests;

use corvid_discord::markdown::Block;
use corvid_discord::model::*;
use corvid_discord::{Event, SendMessage, Store};
use gpui::App;
use parking_lot::RwLock;
use server::Server;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// A rung fake user picks up after this long (ms).
pub const RING_ANSWER_MS: u64 = 1500;
/// Our unanswered ring stops after this long (ms).
pub const RING_TIMEOUT_MS: u64 = 15_000;
/// An incoming call stops ringing us after this long (ms).
pub const INCOMING_RING_MS: u64 = 30_000;

/// Command-line options of the sandbox.
#[derive(Clone, Debug)]
pub struct Options {
    /// The sandbox's own data dir (settings, theme, saved state, socket).
    pub dir: PathBuf,
    /// Save on exit / every few seconds, restore on start.
    pub persist: bool,
    /// Start from the seed (ignore and replace any saved state).
    pub reset: bool,
    /// Line commands to run once the UI is up.
    pub script: Option<PathBuf>,
    /// Listen on `<dir>/control.sock`.
    pub socket: bool,
}

impl Options {
    /// `$XDG_DATA_HOME/corvid-sandbox`, else `~/.local/share/corvid-sandbox`.
    pub fn default_dir() -> PathBuf {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(std::env::temp_dir)
            .join("corvid-sandbox")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.dir.join("control.sock")
    }

    pub fn blob_dir(&self) -> PathBuf {
        self.dir.join("blobs")
    }
}

/// A complete sandbox world.
pub struct World {
    pub store: Store,
    pub ast: HashMap<Id, Vec<Block>>,
    pub server: Server,
}

impl World {
    pub fn seed() -> World {
        let (store, ast, server) = seed::build();
        World { store, ast, server }
    }

    /// The saved world in `opts.dir` (unless `reset`), else the seed.
    pub fn load(opts: &Options) -> World {
        if opts.persist && !opts.reset {
            match persist::load(&opts.dir) {
                Some(Ok((store, server))) => {
                    log::info!("sandbox: restored {}", opts.dir.join(persist::FILE).display());
                    return World { store, ast: HashMap::new(), server };
                }
                Some(Err(e)) => log::warn!("sandbox: {e}; starting from the seed"),
                None => {}
            }
        }
        World::seed()
    }
}

pub struct Sandbox {
    pub srv: RefCell<Server>,
    pub store: Arc<RwLock<Store>>,
    tx: async_channel::Sender<Event>,
    ast: Rc<RefCell<HashMap<Id, Vec<Block>>>>,
    pub opts: Option<Options>,
    log_deletes: Cell<bool>,
    /// Wakes the chatter loop when it is switched on.
    pub(crate) wake: (async_channel::Sender<()>, async_channel::Receiver<()>),
    /// Recent command output (the debug panel shows it).
    pub log: RefCell<VecDeque<String>>,
}

impl Sandbox {
    pub fn new(server: Server, store: Arc<RwLock<Store>>, tx: async_channel::Sender<Event>, ast: Rc<RefCell<HashMap<Id, Vec<Block>>>>, opts: Option<Options>) -> Self {
        blobs::set_dir(opts.as_ref().filter(|o| o.persist).map(|o| o.blob_dir()));
        Sandbox { srv: RefCell::new(server), store, tx, ast, opts, log_deletes: Cell::new(false), wake: async_channel::bounded(1), log: RefCell::default() }
    }

    pub fn set_log_deletes(&self, on: bool) {
        self.log_deletes.set(on);
    }

    pub fn latency(&self) -> u64 {
        self.srv.borrow().latency_ms
    }

    pub fn emit(&self, e: Event) {
        let _ = self.tx.try_send(e);
    }

    /// Run `f` against the server and the store; its events go to the UI.
    pub fn run<R>(&self, f: impl FnOnce(&mut Server, &mut Store) -> (R, Vec<Event>)) -> R {
        let (r, evs, stale) = {
            let mut srv = self.srv.borrow_mut();
            srv.set_log_deletes(self.log_deletes.get());
            let mut s = self.store.write();
            let (r, evs) = f(&mut srv, &mut s);
            (r, evs, std::mem::take(&mut srv.stale_ast))
        };
        if !stale.is_empty() {
            let mut ast = self.ast.borrow_mut();
            for id in stale {
                ast.remove(&id);
            }
        }
        for e in evs {
            self.emit(e);
        }
        r
    }

    pub fn act(&self, f: impl FnOnce(&mut Server, &mut Store) -> Vec<Event>) {
        self.run(|srv, s| ((), f(srv, s)))
    }

    /// Mark the world changed (store-only edits) for the next save.
    pub fn touch(&self) {
        self.srv.borrow_mut().dirty = true;
    }

    /// Run `f` after `ms` (a simulated round trip) on the UI thread.
    pub fn later(self: &Rc<Self>, cx: &mut App, ms: u64, f: impl FnOnce(&Rc<Sandbox>, &mut App) + 'static) {
        let sb = self.clone();
        cx.spawn(async move |cx| {
            if ms > 0 {
                cx.background_executor().timer(Duration::from_millis(ms)).await;
            }
            let _ = cx.update(|cx| f(&sb, cx));
        })
        .detach();
    }

    pub fn note(&self, line: impl Into<String>) {
        let mut l = self.log.borrow_mut();
        l.push_back(line.into());
        while l.len() > 200 {
            l.pop_front();
        }
    }

    // ---- our own send ---------------------------------------------------

    /// `Client::send_message` in the sandbox: a pending echo at once, the
    /// "REST response" after the latency (or a failure for "/fail"), then
    /// maybe an auto-reply with a typing indicator first.
    pub fn send(self: &Rc<Self>, cx: &mut App, channel: Id, msg: SendMessage) {
        // Viewing older messages: back to the present first (as Live does).
        let detached = self.store.read().messages.get(&channel).is_some_and(|w| w.has_more_after);
        if detached {
            self.act(|srv, s| srv.load_latest(s, channel));
        }
        let nonce = corvid_discord::util::nonce_now();
        let nonce_s = nonce.to_string();
        {
            let mut s = self.store.write();
            let guild = s.channels.get(&channel).and_then(|c| c.guild_id);
            let echo = Message {
                id: nonce,
                channel_id: channel,
                guild_id: guild,
                author: s.me.clone(),
                content: msg.content.clone(),
                timestamp: server::iso(crate::fmt::now_ms()),
                nonce: Some(serde_json::Value::String(nonce_s.clone())),
                kind: if msg.reply_to.is_some() { 19 } else { 0 },
                flags: if msg.silent { 1 << 12 } else { 0 },
                message_reference: msg.reply_to.map(|m| MessageReference { kind: 0, message_id: Some(m), channel_id: Some(channel), guild_id: guild }),
                attachments: msg.uploads.iter().map(|u| Attachment { filename: u.filename.clone(), size: u.bytes.len() as u64, content_type: u.content_type.clone(), ..Default::default() }).collect(),
                local: LocalMeta { pending: true, ..Default::default() },
                ..Default::default()
            };
            if let Some(w) = s.messages.get_mut(&channel)
                && !w.has_more_after
            {
                w.messages.push_back(echo);
            }
        }
        self.emit(Event::MessagesChanged { channel });
        let fail = msg.content.contains("/fail");
        let ms = self.latency();
        self.later(cx, ms, move |sb, cx| {
            if fail {
                {
                    let mut s = sb.store.write();
                    if let Some(m) = s.messages.get_mut(&channel).and_then(|w| w.messages.iter_mut().find(|m| m.id == nonce && m.local.pending)) {
                        m.local.pending = false;
                        m.local.failed = true;
                    }
                }
                sb.emit(Event::MessagesChanged { channel });
                sb.emit(Event::Error("Message not sent: sandbox (\"/fail\" in the text)".into()));
                return;
            }
            let content = msg.content.clone();
            sb.act(|srv, s| {
                let me = s.me.id;
                let mut m = srv.compose(s, channel, me, &msg.content);
                m.flags = if msg.silent { 1 << 12 } else { 0 };
                if let Some(r) = msg.reply_to {
                    let reply = srv.message(channel, r).cloned().or_else(|| s.messages.get(&channel).and_then(|w| w.messages.iter().find(|m| m.id == r)).cloned());
                    m.kind = 19;
                    m.message_reference = Some(MessageReference { kind: 0, message_id: Some(r), channel_id: Some(channel), guild_id: m.guild_id });
                    if let Some(reply) = reply {
                        if msg.reply_ping && reply.author.id != me && !m.mentions.iter().any(|u| u.id == reply.author.id) {
                            m.mentions.push(reply.author.clone());
                        }
                        m.referenced_message = Some(Box::new(Message { referenced_message: None, ..reply }));
                    }
                }
                m.attachments = msg
                    .uploads
                    .iter()
                    .enumerate()
                    .map(|(i, u)| {
                        let is_img = u.content_type.as_deref().is_some_and(|c| c.starts_with("image/"));
                        let (w, h) = if is_img { image::load_from_memory(&u.bytes).map(|i| (i.width(), i.height())).unwrap_or((400, 300)) } else { (0, 0) };
                        let name = if u.spoiler && !u.filename.starts_with("SPOILER_") { format!("SPOILER_{}", u.filename) } else { u.filename.clone() };
                        let a = Attachment {
                            id: Id(m.id.0 + 1 + i as u64),
                            filename: name.clone(),
                            description: u.description.clone(),
                            content_type: u.content_type.clone(),
                            size: u.bytes.len() as u64,
                            url: format!("https://cdn.discordapp.com/attachments/{channel}/{}/{name}", m.id),
                            proxy_url: format!("https://media.discordapp.net/attachments/{channel}/{}/{name}", m.id),
                            width: is_img.then_some(w),
                            height: is_img.then_some(h),
                            ..Default::default()
                        };
                        blobs::put(&a.url, u.bytes.to_vec());
                        a
                    })
                    .collect();
                m.sticker_items = msg
                    .sticker_ids
                    .iter()
                    .map(|id| {
                        s.guilds
                            .values()
                            .flat_map(|g| g.stickers.iter())
                            .find(|st| st.id == *id)
                            .map(|st| StickerItem { id: st.id, name: st.name.clone(), format_type: st.format_type })
                            .unwrap_or(StickerItem { id: *id, name: "sticker".into(), format_type: 1 })
                    })
                    .collect();
                srv.sent(s, m, &nonce_s)
            });
            sb.auto_reply(cx, channel, content);
        });
    }

    /// Someone answers, with a typing indicator first.
    fn auto_reply(self: &Rc<Self>, cx: &mut App, channel: Id, content: String) {
        let who = {
            let srv = self.srv.borrow();
            if !srv.auto_reply {
                return;
            }
            crate::demo::auto_reply(&self.store.read(), channel, &content)
        };
        let Some((user, reply)) = who else { return };
        self.later(cx, 600, move |sb, cx| {
            sb.act(|srv, s| srv.typing(s, channel, user));
            sb.later(cx, 2200, move |sb, _| {
                sb.act(|srv, s| {
                    let m = srv.compose(s, channel, user, &reply);
                    srv.post(s, m)
                })
            });
        });
    }


    // ---- DM calls ---------------------------------------------------------

    /// Our ring (`POST .../call/ring`): rung users pick up when the server's
    /// `call_answer` is on; whoever still rings at the timeout stops.
    pub fn ring(self: &Rc<Self>, cx: &mut App, ch: Id, users: Option<Vec<Id>>) {
        let rung = self.run(|srv, s| srv.call_ring(s, ch, users));
        if rung.is_empty() {
            return;
        }
        let (epoch, answer) = {
            let srv = self.srv.borrow();
            (srv.ring_epoch.get(&ch).copied().unwrap_or(0), srv.call_answer)
        };
        let group = self.store.read().channels.get(&ch).is_some_and(|c| c.kind == ChannelKind::GroupDm);
        for (i, u) in rung.iter().copied().enumerate() {
            if answer && (i == 0 || i == 1 && group) {
                self.later(cx, RING_ANSWER_MS + 1000 * i as u64, move |sb, _| {
                    sb.act(|srv, s| if s.calls.get(&ch).is_some_and(|c| c.is_ringing(u)) { srv.voice(s, u, None, Some(ch), false, false) } else { vec![] })
                });
            }
        }
        self.later(cx, RING_TIMEOUT_MS, move |sb, _| {
            sb.act(|srv, s| if srv.ring_epoch.get(&ch).copied().unwrap_or(0) == epoch { srv.call_stop_ringing(s, ch, &rung, false) } else { vec![] })
        });
    }

    /// `caller` calls us in `ch`; unanswered, the ringing stops after a while.
    pub fn incoming_call(self: &Rc<Self>, cx: &mut App, ch: Id, caller: Id) {
        self.act(|srv, s| srv.call_incoming(s, ch, caller));
        let epoch = self.srv.borrow().ring_epoch.get(&ch).copied().unwrap_or(0);
        self.later(cx, INCOMING_RING_MS, move |sb, _| {
            sb.act(|srv, s| {
                if srv.ring_epoch.get(&ch).copied().unwrap_or(0) != epoch {
                    return vec![];
                }
                let ringing = s.calls.get(&ch).map(|c| c.ringing.clone()).unwrap_or_default();
                srv.call_stop_ringing(s, ch, &ringing, false)
            })
        });
    }

    /// We left a 1:1 DM call: the other side hangs up a moment later
    /// (unless we came back).
    pub fn left_call(self: &Rc<Self>, cx: &mut App, ch: Id) {
        let one_to_one = self.store.read().channels.get(&ch).is_some_and(|c| c.kind == ChannelKind::Dm);
        if !one_to_one {
            return;
        }
        self.later(cx, 800, move |sb, _| {
            sb.act(|srv, s| {
                let me = s.me.id;
                if s.voice_members(ch).iter().any(|v| v.user_id == me) { vec![] } else { srv.call_hangup(s, ch) }
            })
        });
    }

    // ---- whole-world operations -------------------------------------------

    /// Back to the seed (and forget the saved state).
    pub fn reset(&self) {
        let w = World::seed();
        {
            let mut s = self.store.write();
            *s = w.store;
        }
        *self.srv.borrow_mut() = w.server;
        *self.ast.borrow_mut() = w.ast;
        blobs::clear();
        if let Some(o) = self.opts.as_ref().filter(|o| o.persist) {
            let _ = persist::save(&o.dir, &persist::to_json(&self.store.read(), &self.srv.borrow()));
        }
        self.emit(Event::Ready);
    }

    /// Save now (persisting sandboxes only). Returns the file written.
    pub fn save(&self) -> Option<Result<PathBuf, String>> {
        let o = self.opts.as_ref().filter(|o| o.persist)?;
        let bytes = persist::to_json(&self.store.read(), &self.srv.borrow());
        let r = persist::save(&o.dir, &bytes).map(|_| o.dir.join(persist::FILE)).map_err(|e| e.to_string());
        if r.is_ok() {
            self.srv.borrow_mut().dirty = false;
        }
        Some(r)
    }
}
