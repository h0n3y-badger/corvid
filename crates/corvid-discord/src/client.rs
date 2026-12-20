//! The client: one gateway connection + REST, running on its own tokio
//! runtime thread. `Client` is a cheap, cloneable, Send + Sync handle whose
//! async methods are executor-agnostic (they hand work to the runtime and
//! await a oneshot), so the GPUI executor can await them directly.
// SPDX-License-Identifier: MIT

use crate::dispatch::{self, Dispatcher};
use crate::event::ConnectionState;
use crate::gateway::{Gateway, GwCmd};
use crate::props::{self, Props};
use crate::rest::{self, Body, FilePart, Http};
use crate::{auth::Token, event::Event, model::*, runtime, store::Store, util};
use parking_lot::{Mutex, RwLock};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::mpsc;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("not logged in")]
    Unauthorized,
    #[error("missing permissions")]
    Forbidden,
    #[error("not found")]
    NotFound,
    #[error("rate limited, retry in {0:.1}s")]
    RateLimited(f64),
    #[error("Discord error {code}: {message}")]
    Api { code: u64, message: String },
    #[error("network: {0}")]
    Network(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// corvid data dir (for the cached build number etc.).
    pub data_dir: PathBuf,
    /// "socks5h://host:port" or "http://..."; empty = direct.
    pub proxy: String,
    /// Locale for X-Discord-Locale / identify (e.g. "en-US").
    pub locale: String,
    /// Status to identify with.
    pub status: Status,
    /// MessageLogger: keep deleted messages and edit history in the store.
    pub log_deletes: bool,
    /// MessageLogger persistence (corvid-mods over the shared msglog store).
    pub log_hooks: Option<crate::msglog_hook::Hooks>,
}

/// A file to upload with a message.
#[derive(Debug, Clone)]
pub struct Upload {
    pub filename: String,
    pub bytes: Arc<[u8]>,
    pub content_type: Option<String>,
    pub spoiler: bool,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SendMessage {
    pub content: String,
    pub reply_to: Option<Id>,
    /// Ping the replied-to author (default true in Discord's UI).
    pub reply_ping: bool,
    pub uploads: Vec<Upload>,
    pub sticker_ids: Vec<Id>,
    /// @silent: no push notifications.
    pub silent: bool,
}


/// One page of forum posts (`Client::forum_posts`).
#[derive(Debug, Clone, Default)]
pub struct ForumPage {
    pub posts: Vec<Id>,
    /// Post id -> its opening message.
    pub first_messages: std::collections::HashMap<Id, Message>,
    pub has_more: bool,
}

#[derive(Clone)]
pub struct Client {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) store: Arc<RwLock<Store>>,
    pub(crate) config: ClientConfig,
    pub(crate) events: async_channel::Sender<Event>,
    pub(crate) http: std::result::Result<Arc<Http>, String>,
    pub(crate) cmds: mpsc::UnboundedSender<GwCmd>,
    pub(crate) focused: Arc<Mutex<Option<Id>>>,
    pub(crate) subscriptions: Arc<Mutex<HashMap<Id, Value>>>,
    /// The token the last ack response handed back (sent with the next ack).
    pub(crate) ack_token: Mutex<Option<String>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.cmds.send(GwCmd::Shutdown);
    }
}

#[derive(Serialize)]
struct MessageReferenceOut {
    guild_id: Option<String>,
    channel_id: String,
    message_id: String,
    #[serde(rename = "type")]
    kind: u8,
}

#[derive(Serialize)]
struct AllowedMentions {
    parse: [&'static str; 3],
    replied_user: bool,
}

#[derive(Serialize)]
struct AttachmentOut {
    id: String,
    filename: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

/// Field order = the web client's send body.
#[derive(Serialize)]
struct SendBody {
    mobile_network_type: &'static str,
    content: String,
    nonce: String,
    tts: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_reference: Option<MessageReferenceOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_mentions: Option<AllowedMentions>,
    flags: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sticker_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<AttachmentOut>,
}

#[derive(Serialize)]
struct AckBody {
    token: Option<String>,
    last_viewed: u64,
}

const TELEMETRY_PATHS: [&str; 4] = ["/science", "/metrics", "/track", "/experiments/telemetry"];

fn de_value<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T> {
    T::deserialize(v).map_err(|e| Error::Other(format!("unexpected response: {e}")))
}

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

impl Client {
    /// Connect with `token`. Events start flowing immediately
    /// (Connection(Connecting) first). Dropping every Client clone and the
    /// receiver shuts the connection down.
    pub fn start(token: Token, config: ClientConfig) -> (Client, async_channel::Receiver<Event>) {
        let (ev_tx, ev_rx) = async_channel::unbounded();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let store = Arc::new(RwLock::new(Store::default()));
        let focused = Arc::new(Mutex::new(None));
        let subscriptions = Arc::new(Mutex::new(HashMap::new()));
        let _ = ev_tx.try_send(Event::Connection(ConnectionState::Connecting));

        // Offline sandbox: no HTTP route, no gateway, nothing read from the
        // data dir; the client reports LoggedOut right away.
        let http = if crate::offline::refuse("Client::start") {
            Err(crate::offline::REFUSED.to_owned())
        } else {
            let build = props::cached_build_number(&config.data_dir).unwrap_or(props::FALLBACK_BUILD_NUMBER);
            rest::build_client(&config.proxy).map(|c| Arc::new(Http::new(c, Arc::new(Props::new(build, &config.locale)), Some(token.clone()))))
        };

        let inner = Arc::new(Inner {
            store: store.clone(),
            config: config.clone(),
            events: ev_tx.clone(),
            http: http.clone(),
            cmds: cmd_tx,
            focused: focused.clone(),
            subscriptions: subscriptions.clone(),
            ack_token: Mutex::new(None),
        });

        match http {
            Ok(http) => {
                runtime::runtime().spawn(async move {
                    // Refresh the web build number (cached 24 h) before identifying.
                    let n = props::resolve_build_number(&http.client(), &config.data_dir, &config.locale).await;
                    if n != http.props().build_number {
                        http.set_props(Arc::new(Props::new(n, &config.locale)));
                    }
                    let h2 = http.clone();
                    let gw = Gateway::new(
                        token,
                        Arc::new(move || h2.props()),
                        config.proxy.clone(),
                        config.status,
                        store,
                        ev_tx,
                        cmd_rx,
                        {
                            let mut d = Dispatcher::new(config.log_deletes, focused);
                            d.hooks = config.log_hooks.clone();
                            d
                        },
                        subscriptions,
                    );
                    gw.run().await;
                });
            }
            Err(e) => {
                let _ = ev_tx.try_send(Event::Error(e.clone()));
                let _ = ev_tx.try_send(Event::Connection(ConnectionState::LoggedOut(format!("can't connect: {e}"))));
            }
        }
        (Client { inner }, ev_rx)
    }

    pub fn store(&self) -> &Arc<RwLock<Store>> {
        &self.inner.store
    }

    pub fn config(&self) -> &ClientConfig {
        &self.inner.config
    }

    /// Close the gateway (logout = also `auth::delete_token`).
    pub fn shutdown(&self) {
        let _ = self.inner.cmds.send(GwCmd::Shutdown);
    }

    fn http(&self) -> Result<Arc<Http>> {
        self.inner.http.clone().map_err(Error::Network)
    }

    fn emit(&self, e: Event) {
        let _ = self.inner.events.try_send(e);
    }

    fn log_hooks(&self) -> Option<crate::msglog_hook::Hooks> {
        self.inner.config.log_hooks.clone().filter(|_| self.inner.config.log_deletes)
    }

    /// MessageLogger: merge the log into a freshly loaded page (blocking
    /// I/O, off the runtime's async workers): logged deletes and edit
    /// histories in its range, plus deletes/edits made while corvid was
    /// closed (which get logged now).
    fn log_page(&self, h: crate::msglog_hook::Hooks, channel: Id, page: Vec<Message>, open_before: bool, open_after: bool) {
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut merge = h.0.page(channel, &page, open_before, open_after);
            for m in merge.offline_deleted.iter_mut() {
                match h.0.deleted(channel, m.id, Some(m), true) {
                    Some(rec) => *m = rec,
                    None => m.local.deleted_at = Some(util::now_ms() as i64),
                }
            }
            for (id, old) in &merge.offline_edited {
                h.0.edited(channel, *id, old);
            }
            if crate::msglog_hook::apply_merge(&mut me.inner.store.write(), channel, merge) {
                me.emit(Event::MessagesChanged { channel });
            }
        });
    }

    pub(crate) fn send_gw(&self, payload: Value) {
        let _ = self.inner.cmds.send(GwCmd::Send(payload.to_string()));
    }

    /// Run `f(http)` on the runtime; executor-agnostic.
    async fn rest<T, F, Fut>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Http>, Client) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        let http = self.http()?;
        let me = self.clone();
        runtime::run(f(http, me)).await.unwrap_or_else(|| Err(Error::Other("task failed".into())))
    }

    // ---- messages -------------------------------------------------------

    /// Fetch up to `limit` (≤100) messages before `before` (None = newest)
    /// into the store; emits MessagesChanged.
    pub async fn load_messages(&self, channel: Id, before: Option<Id>, limit: u8) -> Result<()> {
        let limit = limit.clamp(1, 100);
        self.inner.store.write().messages.entry(channel).or_default().loading = true;
        let res = self
            .rest(move |http, me| async move {
                let mut path = format!("/channels/{channel}/messages?limit={limit}");
                if let Some(b) = before {
                    path.push_str(&format!("&before={b}"));
                }
                let page: Vec<Message> = de_value(&http.get(&path).await?)?;
                let logged = me.log_hooks().map(|h| (h, page.clone()));
                {
                    let mut s = me.inner.store.write();
                    dispatch::absorb_rest_messages(&mut s, &page);
                    dispatch::apply_history(&mut s, channel, page, before, limit as usize);
                }
                me.emit(Event::MessagesChanged { channel });
                if let Some((h, page)) = logged {
                    let open_before = page.len() < limit as usize;
                    me.log_page(h, channel, page, open_before, before.is_none());
                }
                Ok(())
            })
            .await;
        if res.is_err() {
            if let Some(w) = self.inner.store.write().messages.get_mut(&channel) {
                w.loading = false;
            }
            self.emit(Event::MessagesChanged { channel });
        }
        res
    }

    /// Fetch the messages after `after` (scrolling down a window that was
    /// opened around an older message); appends them, emits MessagesChanged.
    pub async fn load_newer(&self, channel: Id, after: Id, limit: u8) -> Result<()> {
        let limit = limit.clamp(1, 100);
        self.inner.store.write().messages.entry(channel).or_default().loading = true;
        let res = self
            .rest(move |http, me| async move {
                let page: Vec<Message> = de_value(&http.get(&format!("/channels/{channel}/messages?after={after}&limit={limit}")).await?)?;
                let logged = me.log_hooks().map(|h| (h, page.clone()));
                let open_after = {
                    let mut s = me.inner.store.write();
                    dispatch::absorb_rest_messages(&mut s, &page);
                    dispatch::apply_newer(&mut s, channel, page, after, limit as usize);
                    !s.messages.get(&channel).is_some_and(|w| w.has_more_after)
                };
                me.emit(Event::MessagesChanged { channel });
                if let Some((h, page)) = logged {
                    me.log_page(h, channel, page, false, open_after);
                }
                Ok(())
            })
            .await;
        if res.is_err() {
            if let Some(w) = self.inner.store.write().messages.get_mut(&channel) {
                w.loading = false;
            }
            self.emit(Event::MessagesChanged { channel });
        }
        res
    }

    /// Load the window around `message` (jump to reply / search result).
    pub async fn load_around(&self, channel: Id, message: Id) -> Result<()> {
        self.rest(move |http, me| async move {
            let page: Vec<Message> = de_value(&http.get(&format!("/channels/{channel}/messages?around={message}&limit=50")).await?)?;
            let logged = me.log_hooks().map(|h| (h, page.clone()));
            {
                let mut s = me.inner.store.write();
                dispatch::absorb_rest_messages(&mut s, &page);
                dispatch::apply_around(&mut s, channel, page, message, 50);
            }
            me.emit(Event::MessagesChanged { channel });
            if let Some((h, page)) = logged {
                me.log_page(h, channel, page, false, false);
            }
            Ok(())
        })
        .await
    }

    /// Sends with a nonce; a pending local echo appears in the store at once
    /// (LocalMeta.pending) and is replaced by the gateway's MESSAGE_CREATE.
    pub async fn send_message(&self, channel: Id, msg: SendMessage) -> Result<Message> {
        let nonce = util::nonce_now();
        let nonce_s = nonce.to_string();
        // local echo
        {
            let mut s = self.inner.store.write();
            let guild = s.channels.get(&channel).and_then(|c| c.guild_id);
            let echo = Message {
                id: nonce,
                channel_id: channel,
                guild_id: guild,
                author: s.me.clone(),
                content: msg.content.clone(),
                timestamp: util::format_iso8601(util::now_ms() as i64),
                nonce: Some(Value::String(nonce_s.clone())),
                kind: if msg.reply_to.is_some() { 19 } else { 0 },
                flags: if msg.silent { 1 << 12 } else { 0 },
                message_reference: msg.reply_to.map(|m| MessageReference { kind: 0, message_id: Some(m), channel_id: Some(channel), guild_id: guild }),
                attachments: msg
                    .uploads
                    .iter()
                    .map(|u| Attachment {
                        filename: u.filename.clone(),
                        size: u.bytes.len() as u64,
                        content_type: u.content_type.clone(),
                        ..Default::default()
                    })
                    .collect(),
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

        let nonce_for_task = nonce_s.clone();
        let res = self
            .rest(move |http, me| async move {
                let guild = me.inner.store.read().channels.get(&channel).and_then(|c| c.guild_id);
                let mut files = Vec::new();
                let mut attachments = Vec::new();
                for (i, u) in msg.uploads.iter().enumerate() {
                    let filename = if u.spoiler && !u.filename.starts_with("SPOILER_") {
                        format!("SPOILER_{}", u.filename)
                    } else {
                        u.filename.clone()
                    };
                    attachments.push(AttachmentOut { id: i.to_string(), filename: filename.clone(), description: u.description.clone() });
                    files.push(FilePart { filename, bytes: u.bytes.clone(), content_type: u.content_type.clone() });
                }
                let body = SendBody {
                    mobile_network_type: "unknown",
                    content: msg.content,
                    nonce: nonce_for_task,
                    tts: false,
                    message_reference: msg.reply_to.map(|m| MessageReferenceOut {
                        guild_id: guild.map(|g| g.to_string()),
                        channel_id: channel.to_string(),
                        message_id: m.to_string(),
                        kind: 0,
                    }),
                    allowed_mentions: (msg.reply_to.is_some() && !msg.reply_ping)
                        .then_some(AllowedMentions { parse: ["users", "roles", "everyone"], replied_user: false }),
                    flags: if msg.silent { 1 << 12 } else { 0 },
                    sticker_ids: msg.sticker_ids.iter().map(|s| s.to_string()).collect(),
                    attachments,
                };
                let body_v = serde_json::to_value(&body).map_err(|e| Error::Other(e.to_string()))?;
                let path = format!("/channels/{channel}/messages");
                let v = if files.is_empty() {
                    http.request(Method::POST, &path, Body::Json(body_v)).await?
                } else {
                    http.request(Method::POST, &path, Body::Multipart(body_v, files)).await?
                };
                de_value::<Message>(&v)
            })
            .await;

        match res {
            Ok(m) => {
                {
                    let mut s = self.inner.store.write();
                    if let Some(w) = s.messages.get_mut(&channel) {
                        dispatch::insert_live(w, m.clone(), Some(&nonce_s));
                    }
                    s.read_states.insert(channel, ReadState { last_message_id: Some(m.id), mention_count: 0 });
                }
                self.emit(Event::MessagesChanged { channel });
                Ok(m)
            }
            Err(e) => {
                {
                    let mut s = self.inner.store.write();
                    if let Some(w) = s.messages.get_mut(&channel)
                        && let Some(m) = w.messages.iter_mut().find(|m| m.id == nonce && m.local.pending)
                    {
                        m.local.pending = false;
                        m.local.failed = true;
                    }
                }
                self.emit(Event::MessagesChanged { channel });
                self.emit(Event::Error(format!("Message not sent: {e}")));
                Err(e)
            }
        }
    }

    /// Remove a failed (or stuck pending) local echo from the store.
    pub fn discard_local(&self, channel: Id, message: Id) {
        if let Some(w) = self.inner.store.write().messages.get_mut(&channel) {
            w.messages.retain(|m| !(m.id == message && (m.local.failed || m.local.pending)));
        }
        self.emit(Event::MessagesChanged { channel });
    }

    pub async fn edit_message(&self, channel: Id, message: Id, content: String) -> Result<()> {
        self.rest(move |http, _| async move {
            http.request(Method::PATCH, &format!("/channels/{channel}/messages/{message}"), Body::Json(json!({ "content": content })))
                .await
                .map(|_| ())
        })
        .await
    }

    pub async fn delete_message(&self, channel: Id, message: Id) -> Result<()> {
        self.rest(move |http, _| async move {
            http.request(Method::DELETE, &format!("/channels/{channel}/messages/{message}"), Body::None).await.map(|_| ())
        })
        .await
    }

    /// `emoji`: unicode emoji, or "name:id" for custom.
    pub async fn add_reaction(&self, channel: Id, message: Id, emoji: &str) -> Result<()> {
        let e = enc(emoji);
        self.rest(move |http, _| async move {
            http.request(
                Method::PUT,
                &format!("/channels/{channel}/messages/{message}/reactions/{e}/@me?location=Message&type=0"),
                Body::None,
            )
            .await
            .map(|_| ())
        })
        .await
    }

    pub async fn remove_reaction(&self, channel: Id, message: Id, emoji: &str) -> Result<()> {
        let e = enc(emoji);
        self.rest(move |http, _| async move {
            http.request(
                Method::DELETE,
                &format!("/channels/{channel}/messages/{message}/reactions/{e}/0/@me?location=Message&burst=false"),
                Body::None,
            )
            .await
            .map(|_| ())
        })
        .await
    }

    /// Forward a message (Discord's "Forward"): a new message in `target`
    /// that carries a snapshot of the original. The optional comment goes as
    /// a normal message right after, like the web client.
    pub async fn forward_message(&self, target: Id, channel: Id, message: Id, comment: Option<String>) -> Result<()> {
        let guild = self.inner.store.read().channels.get(&channel).and_then(|c| c.guild_id);
        let nonce = util::nonce_now().to_string();
        self.rest(move |http, _| async move {
            let mut r = json!({ "type": 1, "message_id": message, "channel_id": channel });
            if let Some(g) = guild {
                r["guild_id"] = json!(g);
            }
            http.request(Method::POST, &format!("/channels/{target}/messages"), Body::Json(json!({ "message_reference": r, "nonce": nonce, "tts": false, "flags": 0 })))
                .await
                .map(|_| ())
        })
        .await?;
        if let Some(c) = comment.filter(|c| !c.trim().is_empty()) {
            self.send_message(target, SendMessage { content: c, reply_ping: true, ..Default::default() }).await?;
        }
        Ok(())
    }

    pub async fn pin(&self, channel: Id, message: Id, pinned: bool) -> Result<()> {
        self.rest(move |http, _| async move {
            let m = if pinned { Method::PUT } else { Method::DELETE };
            http.request(m, &format!("/channels/{channel}/messages/pins/{message}"), Body::None).await.map(|_| ())
        })
        .await
    }

    pub async fn pinned_messages(&self, channel: Id) -> Result<Vec<Message>> {
        self.rest(move |http, me| async move {
            let v = http.get(&format!("/channels/{channel}/messages/pins?limit=50")).await?;
            let msgs: Vec<Message> = match v.get("items").and_then(Value::as_array) {
                Some(items) => items.iter().filter_map(|i| i.get("message")).filter_map(|m| Message::deserialize(m).ok()).collect(),
                None => de_value(&v)?,
            };
            dispatch::absorb_rest_messages(&mut me.inner.store.write(), &msgs);
            Ok(msgs)
        })
        .await
    }

    /// POST /typing (the UI rate-limits to once per 8 s while typing).
    pub async fn start_typing(&self, channel: Id) -> Result<()> {
        self.rest(move |http, _| async move {
            http.request(Method::POST, &format!("/channels/{channel}/typing"), Body::None).await.map(|_| ())
        })
        .await
    }

    /// Mark read up to `message`; updates the read state locally first.
    pub async fn ack(&self, channel: Id, message: Id) -> Result<()> {
        {
            let mut s = self.inner.store.write();
            let rs = s.read_states.entry(channel).or_default();
            if rs.last_message_id >= Some(message) && rs.mention_count == 0 {
                return Ok(());
            }
            rs.last_message_id = rs.last_message_id.max(Some(message));
            rs.mention_count = 0;
        }
        self.emit(Event::ReadStateChanged { channel });
        self.rest(move |http, me| async move {
            let token = me.inner.ack_token.lock().clone();
            let body = AckBody { token, last_viewed: util::last_viewed_days(util::now_ms()) };
            let v = http
                .request(
                    Method::POST,
                    &format!("/channels/{channel}/messages/{message}/ack"),
                    Body::Json(serde_json::to_value(&body).map_err(|e| Error::Other(e.to_string()))?),
                )
                .await?;
            if let Some(t) = v.get("token") {
                *me.inner.ack_token.lock() = t.as_str().map(str::to_owned);
            }
            Ok(())
        })
        .await
    }

    /// Guild message search (content), newest first.
    pub async fn search(&self, guild: Option<Id>, channel: Option<Id>, query: &str, offset: u32) -> Result<Vec<Message>> {
        let q = enc(query);
        self.rest(move |http, me| async move {
            let path = match (guild, channel) {
                (Some(g), Some(c)) => format!("/guilds/{g}/messages/search?content={q}&channel_id={c}&offset={offset}"),
                (Some(g), None) => format!("/guilds/{g}/messages/search?content={q}&offset={offset}"),
                (None, Some(c)) => format!("/channels/{c}/messages/search?content={q}&offset={offset}"),
                (None, None) => return Err(Error::Other("search needs a guild or channel".into())),
            };
            let v = http.get(&path).await?;
            let mut out = Vec::new();
            for group in v.get("messages").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
                let candidates: Vec<&Value> = match group {
                    Value::Array(a) => a.iter().collect(),
                    other => vec![other],
                };
                let hit = candidates.iter().find(|m| m.get("hit").and_then(Value::as_bool).unwrap_or(false)).or(candidates.first());
                if let Some(m) = hit.and_then(|m| Message::deserialize(*m).ok()) {
                    out.push(m);
                }
            }
            dispatch::absorb_rest_messages(&mut me.inner.store.write(), &out);
            Ok(out)
        })
        .await
    }

    /// Forum / media channel posts, newest activity first (the web client's
    /// `threads/search`), archived ones included. Posts go into the store as
    /// channels; their opening messages come back with them.
    pub async fn forum_posts(&self, channel: Id, offset: u32) -> Result<ForumPage> {
        self.rest(move |http, me| async move {
            let v = http
                .get(&format!("/channels/{channel}/threads/search?archived=true&sort_by=last_message_time&sort_order=desc&limit=25&tag_setting=match_some&offset={offset}"))
                .await?;
            let arr = |k: &str| v.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
            let guild = me.inner.store.read().channels.get(&channel).and_then(|c| c.guild_id);
            let mut page = ForumPage { has_more: v.get("has_more").and_then(Value::as_bool).unwrap_or(false), ..Default::default() };
            let firsts: Vec<Message> = arr("first_messages").iter().filter_map(|m| Message::deserialize(m).ok()).collect();
            {
                let mut s = me.inner.store.write();
                for t in arr("threads") {
                    if let Ok(ch) = Channel::deserialize(&t) {
                        page.posts.push(ch.id);
                        dispatch::insert_channel(&mut s, ch, guild, None);
                    }
                }
                dispatch::absorb_rest_messages(&mut s, &firsts);
            }
            page.first_messages = firsts.into_iter().map(|m| (m.channel_id, m)).collect();
            log::debug!("forum {channel}: {} posts, {} opening messages, more: {}", page.posts.len(), page.first_messages.len(), page.has_more);
            Ok(page)
        })
        .await
    }

    // ---- channels / guilds ---------------------------------------------

    /// Open (or find) the DM channel with a user.
    pub async fn open_dm(&self, user: Id) -> Result<Id> {
        {
            let s = self.inner.store.read();
            if let Some(c) = s.private_channels.iter().find(|c| {
                s.channels.get(c).is_some_and(|ch| ch.kind == ChannelKind::Dm && ch.recipient_ids == [user])
            }) {
                return Ok(*c);
            }
        }
        self.rest(move |http, me| async move {
            let v = http.request(Method::POST, "/users/@me/channels", Body::Json(json!({ "recipients": [user.to_string()] }))).await?;
            let ch: Channel = de_value(&v)?;
            let id = ch.id;
            dispatch::insert_channel(&mut me.inner.store.write(), ch, None, v.get("recipients"));
            me.emit(Event::ChannelChanged(id));
            Ok(id)
        })
        .await
    }

    /// Tell the gateway which channel we're looking at: member list
    /// subscription (op 37, ranges [[0,99]]) + typing/threads for the guild.
    pub fn focus_channel(&self, guild: Option<Id>, channel: Id) {
        *self.inner.focused.lock() = Some(channel);
        let Some(g) = guild else { return };
        let sub = json!({
            "typing": true,
            "threads": true,
            "activities": true,
            "channels": { channel.to_string(): [[0, 99]] },
        });
        self.inner.subscriptions.lock().insert(g, sub.clone());
        self.send_gw(json!({"op": 37, "d": {"subscriptions": { g.to_string(): sub }}}));
    }

    /// Ask for more of the member list (range start, multiple of 100).
    pub fn member_list_range(&self, guild: Id, channel: Id, start: u32) {
        let start = start / 100 * 100;
        let mut ranges = vec![[0u32, 99]];
        if start > 0 {
            ranges.push([start, start + 99]);
        }
        ranges.push([start + 100, start + 199]);
        let sub = json!({
            "typing": true,
            "threads": true,
            "activities": true,
            "channels": { channel.to_string(): ranges },
        });
        self.inner.subscriptions.lock().insert(guild, sub.clone());
        self.send_gw(json!({"op": 37, "d": {"subscriptions": { guild.to_string(): sub }}}));
    }

    /// op 8: fetch members we lack (authors of visible messages).
    pub fn request_members(&self, guild: Id, users: Vec<Id>) {
        let mut users = users;
        users.sort();
        users.dedup();
        for chunk in users.chunks(100) {
            let ids: Vec<String> = chunk.iter().map(|u| u.to_string()).collect();
            self.send_gw(json!({"op": 8, "d": {"guild_id": [guild.to_string()], "user_ids": ids, "presences": false}}));
        }
    }

    /// Full profile (bio, banner, connections, mutual guilds).
    pub async fn user_profile(&self, user: Id, guild: Option<Id>) -> Result<serde_json::Value> {
        self.rest(move |http, _| async move {
            let mut path = format!("/users/{user}/profile?type=popout&with_mutual_guilds=true&with_mutual_friends=true&with_mutual_friends_count=false");
            if let Some(g) = guild {
                path.push_str(&format!("&guild_id={g}"));
            }
            http.get(&path).await
        })
        .await
    }

    async fn patch_guild_settings(&self, guild_key: String, body: Value) -> Result<()> {
        self.rest(move |http, me| async move {
            let v = http.request(Method::PATCH, &format!("/users/@me/guilds/{guild_key}/settings"), Body::Json(body)).await?;
            if v.is_object() {
                let (k, set) = dispatch::guild_settings_of(&v);
                me.inner.store.write().guild_settings.insert(k, set);
                me.emit(Event::SettingsChanged);
            }
            Ok(())
        })
        .await
    }

    pub async fn set_guild_muted(&self, guild: Id, muted: bool) -> Result<()> {
        if let Some(s) = self.inner.store.write().guild_settings.get_mut(&guild) {
            s.muted = muted;
        }
        self.emit(Event::SettingsChanged);
        let body = if muted {
            json!({"muted": true, "mute_config": {"selected_time_window": -1, "end_time": null}})
        } else {
            json!({"muted": false})
        };
        self.patch_guild_settings(guild.to_string(), body).await
    }

    pub async fn set_channel_muted(&self, channel: Id, muted: bool) -> Result<()> {
        let guild = {
            let mut s = self.inner.store.write();
            let guild = s.channels.get(&channel).and_then(|c| c.guild_id);
            let set = s.guild_settings.entry(guild.unwrap_or(Id(0))).or_default();
            if muted {
                set.muted_channels.insert(channel);
            } else {
                set.muted_channels.remove(&channel);
            }
            guild
        };
        self.emit(Event::SettingsChanged);
        let ov = if muted {
            json!({"muted": true, "mute_config": {"selected_time_window": -1, "end_time": null}})
        } else {
            json!({"muted": false})
        };
        let key = guild.map(|g| g.to_string()).unwrap_or_else(|| "@me".into());
        self.patch_guild_settings(key, json!({"channel_overrides": { channel.to_string(): ov }})).await
    }

    pub async fn set_category_collapsed(&self, guild: Id, category: Id, collapsed: bool) -> Result<()> {
        {
            let mut s = self.inner.store.write();
            let set = s.guild_settings.entry(guild).or_default();
            if collapsed {
                set.collapsed_channels.insert(category);
            } else {
                set.collapsed_channels.remove(&category);
            }
        }
        self.emit(Event::SettingsChanged);
        self.patch_guild_settings(guild.to_string(), json!({"channel_overrides": { category.to_string(): {"collapsed": collapsed} }})).await
    }

    // ---- presence / voice ----------------------------------------------

    pub fn set_status(&self, status: Status) {
        self.inner.store.write().status = status;
        self.emit(Event::SettingsChanged);
        let st = crate::proto::status_str(status);
        self.send_gw(json!({"op": 3, "d": {"status": st, "since": 0, "activities": [], "afk": false}}));
        // Persist like the web client: PATCH the settings proto.
        if let Ok(http) = self.http() {
            use base64::Engine;
            let proto = base64::engine::general_purpose::STANDARD.encode(crate::proto::encode_status(status));
            runtime::runtime().spawn(async move {
                if let Err(e) = http.request(Method::PATCH, "/users/@me/settings-proto/1", Body::Json(json!({ "settings": proto }))).await {
                    log::warn!("saving status failed: {e}");
                }
            });
        }
    }

    /// op 4. `channel: None` leaves voice. For DM calls `guild` is None and
    /// the call must already exist or be rung (`ring`).
    pub fn set_voice_state(&self, guild: Option<Id>, channel: Option<Id>, self_mute: bool, self_deaf: bool) {
        self.send_gw(json!({"op": 4, "d": {
            "guild_id": guild.map(|g| g.to_string()),
            "channel_id": channel.map(|c| c.to_string()),
            "self_mute": self_mute,
            "self_deaf": self_deaf,
            "self_video": false,
            "flags": 0,
        }}));
    }

    /// Ring the recipients of a DM / group DM call.
    pub async fn ring(&self, channel: Id) -> Result<()> {
        self.ring_users(channel, None).await
    }

    /// Ring some recipients of a DM / group DM call (None = everyone).
    pub async fn ring_users(&self, channel: Id, users: Option<Vec<Id>>) -> Result<()> {
        let recipients = users.map(|u| u.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        self.rest(move |http, _| async move {
            http.request(Method::POST, &format!("/channels/{channel}/call/ring"), Body::Json(json!({ "recipients": recipients })))
                .await
                .map(|_| ())
        })
        .await
    }

    /// Stop ringing `users` for a DM / group DM call: with our own id this
    /// declines an incoming call (what Discord's client sends on Decline).
    pub async fn stop_ringing(&self, channel: Id, users: Vec<Id>) -> Result<()> {
        let recipients: Vec<String> = users.iter().map(|x| x.to_string()).collect();
        self.rest(move |http, _| async move {
            http.request(Method::POST, &format!("/channels/{channel}/call/stop-ringing"), Body::Json(json!({ "recipients": recipients })))
                .await
                .map(|_| ())
        })
        .await
    }

    /// Raw authenticated GET on the REST API ("/users/@me" style path) for
    /// features without a typed wrapper yet.
    pub async fn get_json(&self, path: &str) -> Result<serde_json::Value> {
        if !path.starts_with('/') || path.contains("://") || path.contains("..") {
            return Err(Error::Other("path must be an API path like /users/@me".into()));
        }
        let lower = path.to_ascii_lowercase();
        if TELEMETRY_PATHS.iter().any(|t| lower.starts_with(t)) {
            return Err(Error::Other("corvid never calls telemetry endpoints".into()));
        }
        let path = path.to_owned();
        self.rest(move |http, _| async move { http.get(&path).await }).await
    }
}
