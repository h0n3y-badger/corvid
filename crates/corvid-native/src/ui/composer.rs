//! Message composer: multi-line input, reply/edit bars, uploads (picker,
//! paste, drag-drop), @ # : autocomplete, emoji picker, typing indicator
//! throttle, slowmode, permission gate, per-channel drafts.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::{Changes, Session};
use crate::settings::UiSettings;
use crate::theme::pal;
use crate::ui::actions::MarkRead;
use crate::ui::emoji::{EmojiPicked, EmojiPicker, PickerClosed};
use crate::ui::widgets::{icon_button, tooltip};
use corvid_discord::model::{perms, ChannelKind, Emoji, Id};
use corvid_discord::{SendMessage, Upload};
use gpui::{div, img, prelude::*, px, AnyElement, Context, Entity, FontWeight, SharedString, Task, Window};
use gpui_component::input::{Enter, Escape, IndentInline, InputEvent, MoveDown, MoveUp, Textarea, TextareaState};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_UPLOAD: u64 = 500 << 20;

#[derive(Clone)]
enum Src {
    Path(PathBuf),
    Bytes(Arc<[u8]>, Arc<gpui::Image>),
}

#[derive(Clone)]
struct Pending {
    name: String,
    src: Src,
    size: u64,
    spoiler: bool,
    image: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum AcKind {
    User,
    Channel,
    Emoji,
}

#[derive(Clone, Debug)]
struct AcItem {
    label: String,
    sub: Option<String>,
    /// Text put into the input.
    insert: String,
    /// What `insert` becomes on send (mentions, custom emoji), if different.
    token: Option<String>,
    icon: Option<String>,
}

struct Ac {
    kind: AcKind,
    start: usize,
    items: Vec<AcItem>,
    sel: usize,
}

/// A message left the composer (the chat snaps to the present).
pub struct MessageSent;

impl gpui::EventEmitter<MessageSent> for Composer {}

pub struct Composer {
    session: Entity<Session>,
    channel: Option<Id>,
    input: Entity<TextareaState>,
    drafts: HashMap<Id, String>,
    reply: Option<(Id, bool)>,
    editing: Option<Id>,
    uploads: Vec<Pending>,
    /// Readable text → wire token, applied on send ("@Alice" → "<@123>").
    tokens: Vec<(String, String)>,
    ac: Option<Ac>,
    picker: Option<(Entity<EmojiPicker>, Option<Id>, Vec<gpui::Subscription>)>,
    /// When a click outside closed the picker: the same click landing on the
    /// emoji button must not reopen it.
    picker_closed_at: Option<std::time::Instant>,
    last_typing: Option<Instant>,
    slow_until: Option<Instant>,
    _slow_tick: Option<Task<()>>,
    _subs: Vec<gpui::Subscription>,
}

fn content_type(name: &str) -> Option<String> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    Some(
        match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "avif" => "image/avif",
            "mp4" => "video/mp4",
            "webm" => "video/webm",
            "mov" => "video/quicktime",
            "mkv" => "video/x-matroska",
            "mp3" => "audio/mpeg",
            "ogg" | "opus" => "audio/ogg",
            "wav" => "audio/wav",
            "flac" => "audio/flac",
            "txt" | "log" | "md" | "rs" | "py" | "toml" | "json" => "text/plain",
            "pdf" => "application/pdf",
            "zip" => "application/zip",
            _ => return None,
        }
        .to_owned(),
    )
}

/// The @/#/: trigger left of the cursor, if any: (kind, byte offset of the
/// trigger, query).
fn trigger(text: &str, cursor: usize) -> Option<(AcKind, usize, String)> {
    let before = text.get(..cursor)?;
    let start = before.rfind(['@', '#', ':'])?;
    let query = &before[start + 1..];
    if query.chars().any(char::is_whitespace) || query.len() > 32 {
        return None;
    }
    let prev_ok = before[..start].chars().next_back().is_none_or(|c| c.is_whitespace() || c == '(');
    if !prev_ok {
        return None;
    }
    let kind = match &before[start..start + 1] {
        "@" => AcKind::User,
        "#" => AcKind::Channel,
        _ => {
            if query.chars().count() < 2 {
                return None;
            }
            AcKind::Emoji
        }
    };
    Some((kind, start, query.to_owned()))
}

/// Apply readable→token substitutions (longest label first, so "@Al" can't
/// eat "@Alice").
fn encode(text: &str, tokens: &[(String, String)]) -> String {
    let mut t: Vec<&(String, String)> = tokens.iter().collect();
    t.sort_by_key(|(l, _)| std::cmp::Reverse(l.len()));
    let mut out = text.to_owned();
    for (label, token) in t {
        out = out.replace(label.as_str(), token);
    }
    out
}

impl Composer {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 14).placeholder("Message"));
        let subs = vec![
            cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::Change = ev {
                    this.on_change(window, cx);
                }
            }),
            cx.subscribe(&session, |this, _, ch: &Changes, cx| {
                if ch.channels || ch.settings {
                    cx.notify();
                }
                let _ = this;
            }),
        ];
        Composer {
            session,
            channel: None,
            input,
            drafts: HashMap::new(),
            reply: None,
            editing: None,
            uploads: vec![],
            tokens: vec![],
            ac: None,
            picker: None,
            picker_closed_at: None,
            last_typing: None,
            slow_until: None,
            _slow_tick: None,
            _subs: subs,
        }
    }

    pub fn editing(&self) -> Option<Id> {
        self.editing
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| s.focus(window, cx));
    }

    pub fn set_channel(&mut self, channel: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        if channel == self.channel {
            return;
        }
        if let Some(old) = self.channel {
            let text = self.input.read(cx).value().to_string();
            if self.editing.is_none() && !text.trim().is_empty() {
                self.drafts.insert(old, text);
            } else {
                self.drafts.remove(&old);
            }
        }
        self.channel = channel;
        self.reply = None;
        self.editing = None;
        self.uploads.clear();
        self.ac = None;
        self.picker = None;
        self.last_typing = None;
        self.slow_until = None;
        let draft = channel.and_then(|c| self.drafts.get(&c).cloned()).unwrap_or_default();
        let placeholder = channel.map(|c| {
            let s = self.session.read(cx);
            let st = s.store();
            match st.channels.get(&c) {
                Some(ch) if ch.kind.is_private() => format!("Message @{}", st.channel_name(c)),
                Some(_) => format!("Message #{}", st.channel_name(c)),
                None => "Message".into(),
            }
        });
        self.input.update(cx, |s, cx| {
            s.set_value(draft, window, cx);
            if let Some(p) = placeholder {
                s.set_placeholder(p, window, cx);
            }
        });
        if channel.is_some() {
            self.focus(window, cx);
        }
        cx.notify();
    }

    fn set_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| {
            let end = text.len();
            s.set_value(text, window, cx);
            s.set_selected_range(end..end, cx);
            s.focus(window, cx);
        });
    }

    pub fn reply_to(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.cancel_edit(window, cx);
        }
        self.reply = Some((id, true));
        self.focus(window, cx);
        cx.notify();
    }

    /// Readable version of a stored body: mention tokens → "@name" (and
    /// remembered for the way back).
    fn decode(&mut self, content: &str, cx: &Context<Self>) -> String {
        let session = self.session.read(cx);
        let s = session.store();
        let guild = self.channel.and_then(|c| s.channels.get(&c)).and_then(|c| c.guild_id);
        let mut out = String::new();
        let mut rest = content;
        while let Some(i) = rest.find('<') {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            let Some(j) = tail.find('>') else {
                out.push_str(tail);
                rest = "";
                break;
            };
            let tok = &tail[..=j];
            let inner = &tok[1..tok.len() - 1];
            let readable = if let Some(id) = inner.strip_prefix("@!").or(inner.strip_prefix('@')).filter(|x| !x.starts_with('&')).and_then(|x| x.parse::<u64>().ok()) {
                Some(format!("@{}", s.display_name(guild, Id(id))))
            } else if let Some(id) = inner.strip_prefix('#').and_then(|x| x.parse::<u64>().ok()) {
                Some(format!("#{}", s.channel_name(Id(id))))
            } else if let Some(id) = inner.strip_prefix("@&").and_then(|x| x.parse::<u64>().ok()) {
                guild.and_then(|g| s.guilds.get(&g)).and_then(|g| g.roles.iter().find(|r| r.id == Id(id))).map(|r| format!("@{}", r.name))
            } else {
                let parts: Vec<&str> = inner.split(':').collect();
                (parts.len() == 3 && (parts[0].is_empty() || parts[0] == "a")).then(|| format!(":{}:", parts[1]))
            };
            match readable {
                Some(r) => {
                    if !self.tokens.iter().any(|(l, _)| *l == r) {
                        self.tokens.push((r.clone(), tok.to_owned()));
                    }
                    out.push_str(&r);
                }
                None => out.push_str(tok),
            }
            rest = &tail[j + 1..];
        }
        out.push_str(rest);
        out
    }

    pub fn edit(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ch) = self.channel else { return };
        let content = {
            let s = self.session.read(cx);
            let st = s.store();
            st.messages.get(&ch).and_then(|cm| cm.messages.iter().rev().find(|m| m.id == id)).map(|m| m.content.clone())
        };
        let Some(content) = content else { return };
        if self.editing.is_none() {
            let draft = self.input.read(cx).value().to_string();
            if !draft.trim().is_empty() {
                self.drafts.insert(ch, draft);
            }
        }
        self.reply = None;
        self.editing = Some(id);
        let text = self.decode(&content, cx);
        self.set_text(text, window, cx);
        self.notify_chat(cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        let draft = self.channel.and_then(|c| self.drafts.remove(&c)).unwrap_or_default();
        self.set_text(draft, window, cx);
        self.notify_chat(cx);
        cx.notify();
    }

    /// The chat rows depend on which message is being edited.
    fn notify_chat(&self, cx: &mut Context<Self>) {
        if let Some(c) = self.channel {
            let mut ch = Changes::default();
            ch.messages.insert(c);
            self.session.update(cx, |_, cx| cx.emit(ch));
        }
    }

    fn last_own_message(&self, cx: &Context<Self>) -> Option<Id> {
        let ch = self.channel?;
        let s = self.session.read(cx);
        let st = s.store();
        let me = st.me.id;
        st.messages.get(&ch)?.messages.iter().rev().take(100).find(|m| m.author.id == me && !m.is_system() && !m.local.pending && !m.local.failed && m.local.deleted_at.is_none()).map(|m| m.id)
    }

    // ---- uploads ----

    pub fn add_paths(&mut self, paths: Vec<PathBuf>, _window: &mut Window, cx: &mut Context<Self>) {
        if self.channel.is_none() || self.editing.is_some() {
            return;
        }
        for p in paths {
            let Ok(meta) = std::fs::metadata(&p) else { continue };
            if !meta.is_file() {
                continue;
            }
            if meta.len() > MAX_UPLOAD {
                self.session.update(cx, |s, cx| s.emit_error(format!("{} is too large to upload.", p.display()), cx));
                continue;
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
            let image = content_type(&name).is_some_and(|c| c.starts_with("image/"));
            self.uploads.push(Pending { name, src: Src::Path(p), size: meta.len(), spoiler: false, image });
        }
        self.uploads.truncate(10);
        cx.notify();
    }

    fn add_image(&mut self, image: &gpui::Image, cx: &mut Context<Self>) {
        let ext = match image.format {
            gpui::ImageFormat::Png => "png",
            gpui::ImageFormat::Jpeg => "jpg",
            gpui::ImageFormat::Webp => "webp",
            gpui::ImageFormat::Gif => "gif",
            gpui::ImageFormat::Bmp => "bmp",
            gpui::ImageFormat::Tiff => "tiff",
            _ => "png",
        };
        let bytes: Arc<[u8]> = image.bytes.clone().into();
        let preview = Arc::new(gpui::Image::from_bytes(image.format, image.bytes.clone()));
        let n = self.uploads.len() + 1;
        self.uploads.push(Pending { name: format!("image{}.{ext}", if n > 1 { n.to_string() } else { String::new() }), size: bytes.len() as u64, src: Src::Bytes(bytes, preview), spoiler: false, image: true });
        cx.notify();
    }

    fn pick_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The FileChooser portal identifies us via /proc/self/root, which the
        // non-dumpable hardening forbids: allow it while the request goes out
        // (the portal looks us up on receipt and caches it per connection).
        let portal = corvid_discord::auth::PortalWindow::open();
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Upload".into()) });
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
            drop(portal);
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update_in(cx, |this, window, cx| this.add_paths(paths, window, cx));
            }
        })
        .detach();
    }

    // ---- autocomplete ----

    fn on_change(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let s = self.input.read(cx);
            (s.value().to_string(), s.cursor())
        };
        // Typing indicator, at most every 8 s (Discord's own cadence).
        if !text.is_empty() && self.editing.is_none() && !cx.global::<UiSettings>().silent_typing && self.last_typing.is_none_or(|t| t.elapsed() > Duration::from_secs(8)) {
            if let Some(c) = self.channel {
                self.last_typing = Some(Instant::now());
                let b = self.session.read(cx).backend.clone();
                b.start_typing(cx, c);
            }
        }
        self.ac = trigger(&text, cursor).and_then(|(kind, start, q)| {
            let items = self.suggest(kind, &q.to_lowercase(), cx);
            (!items.is_empty()).then_some(Ac { kind, start, items, sel: 0 })
        });
        // Forget tokens whose label is gone.
        self.tokens.retain(|(l, _)| text.contains(l.as_str()));
        cx.notify();
    }

    fn suggest(&self, kind: AcKind, q: &str, cx: &Context<Self>) -> Vec<AcItem> {
        let Some(ch) = self.channel else { return vec![] };
        let session = self.session.read(cx);
        let s = session.store();
        let guild = s.channels.get(&ch).and_then(|c| c.guild_id);
        let mut scored: Vec<(i32, AcItem)> = vec![];
        let score = |name: &str| if q.is_empty() { Some(0) } else { crate::fmt::fuzzy(q, &name.to_lowercase()) };
        match kind {
            AcKind::User => {
                let users: Vec<Id> = match guild {
                    Some(g) => s.members.get(&g).map(|m| m.keys().copied().collect()).unwrap_or_default(),
                    None => s.channels.get(&ch).map(|c| c.recipient_ids.clone()).unwrap_or_default(),
                };
                for u in users {
                    let Some(user) = s.users.get(&u) else { continue };
                    let name = s.display_name(guild, u);
                    let best = score(&name).max(score(&user.username));
                    if let Some(sc) = best {
                        let online = s.presences.get(&u).is_some_and(|p| !matches!(p.status, corvid_discord::model::Status::Offline));
                        scored.push((sc + online as i32, AcItem { label: name.clone(), sub: Some(user.username.clone()), insert: format!("@{name}"), token: Some(format!("<@{u}>")), icon: Some(user.avatar_url(64)) }));
                    }
                }
                if let Some(g) = guild.and_then(|g| s.guilds.get(&g)) {
                    for r in g.roles.iter().filter(|r| r.mentionable && r.id != g.id) {
                        if let Some(sc) = score(&r.name) {
                            scored.push((sc - 1, AcItem { label: r.name.clone(), sub: Some("Role".into()), insert: format!("@{}", r.name), token: Some(format!("<@&{}>", r.id)), icon: None }));
                        }
                    }
                    for (n, d) in [("everyone", "Notify everyone who has permission to view this channel"), ("here", "Notify everyone online")] {
                        if let Some(sc) = score(n) {
                            scored.push((sc - 2, AcItem { label: format!("@{n}"), sub: Some(d.into()), insert: format!("@{n}"), token: None, icon: None }));
                        }
                    }
                }
            }
            AcKind::Channel => {
                let Some(g) = guild else { return vec![] };
                for c in s.guild_channels.get(&g).into_iter().flatten() {
                    let Some(chan) = s.channels.get(c) else { continue };
                    if !chan.kind.has_messages() || chan.kind == ChannelKind::Category {
                        continue;
                    }
                    let name = s.channel_name(*c);
                    if let Some(sc) = score(&name) {
                        let cat = chan.parent_id.map(|p| s.channel_name(p).to_uppercase());
                        scored.push((sc, AcItem { label: name.clone(), sub: cat, insert: format!("#{name}"), token: Some(format!("<#{c}>")), icon: None }));
                    }
                }
            }
            AcKind::Emoji => {
                drop(s);
                for (_, items) in crate::ui::emoji::custom(session, guild, cx.global::<UiSettings>().fake_nitro.enabled) {
                    for it in items {
                        if let Some(sc) = score(&it.name) {
                            let id = it.emoji.id.unwrap_or_default();
                            let token = format!("<{}:{}:{id}>", if it.emoji.animated { "a" } else { "" }, it.name);
                            scored.push((sc + 3, AcItem { label: format!(":{}:", it.name), sub: None, insert: format!(":{}:", it.name), token: Some(token), icon: it.url.clone() }));
                        }
                    }
                }
                for e in emojis::iter() {
                    if e.skin_tone().is_some_and(|t| t != emojis::SkinTone::Default) {
                        continue;
                    }
                    if let Some((sc, code)) = e.shortcodes().filter_map(|c| score(c).map(|s| (s, c))).max_by_key(|x| x.0) {
                        scored.push((sc, AcItem { label: format!(":{code}:"), sub: Some(e.as_str().to_owned()), insert: e.as_str().to_owned(), token: None, icon: None }));
                    }
                }
                scored.sort_by_key(|(s, i)| (std::cmp::Reverse(*s), i.label.len()));
                scored.truncate(10);
                return scored.into_iter().map(|(_, i)| i).collect();
            }
        }
        scored.sort_by_key(|(s, i)| (std::cmp::Reverse(*s), i.label.to_lowercase()));
        scored.truncate(10);
        scored.into_iter().map(|(_, i)| i).collect()
    }

    fn accept(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ac) = self.ac.take() else { return };
        let Some(item) = ac.items.get(ix).cloned() else { return };
        let cursor = self.input.read(cx).cursor();
        let text = format!("{} ", item.insert);
        self.input.update(cx, |s, cx| {
            s.set_selected_range(ac.start..cursor, cx);
            s.replace(text, window, cx);
        });
        if let Some(tok) = item.token.clone() {
            if !self.tokens.iter().any(|(l, _)| *l == item.insert) {
                self.tokens.push((item.insert.clone(), tok));
            }
        }
        if ac.kind == AcKind::Emoji {
            let key = match &item.sub {
                Some(uni) => uni.clone(),
                None => item.token.as_deref().map(|t| t.trim_matches(['<', '>']).trim_start_matches("a:").trim_start_matches(':').to_owned()).unwrap_or_default(),
            };
            let dir = self.session.read(cx).backend.data_dir.clone();
            let st = cx.global_mut::<UiSettings>();
            st.push_recent_emoji(&key);
            st.save(&dir);
        }
        self.ac = None;
        cx.notify();
    }

    // ---- emoji picker ----

    fn open_picker(&mut self, target: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_none() && self.picker_closed_at.take().is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(400)) {
            return;
        }
        if self.picker.as_ref().is_some_and(|(_, t, _)| *t == target) {
            self.picker = None;
            cx.notify();
            return;
        }
        let title = if target.is_some() { "Add a reaction" } else { "Insert emoji" };
        let picker = cx.new(|cx| EmojiPicker::new(self.session.clone(), title, window, cx));
        let subs = vec![
            cx.subscribe_in(&picker, window, move |this, _, ev: &EmojiPicked, window, cx| this.picked(ev.0.clone(), target, window, cx)),
            cx.subscribe_in(&picker, window, |this, _, _: &PickerClosed, window, cx| {
                this.picker = None;
                this.focus(window, cx);
                cx.notify();
            }),
        ];
        self.picker = Some((picker, target, subs));
        cx.notify();
    }

    pub fn open_reaction_picker(&mut self, msg: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.open_picker(Some(msg), window, cx);
    }

    fn picked(&mut self, e: Emoji, target: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        let key = crate::backend::emoji_key(&e);
        let dir = self.session.read(cx).backend.data_dir.clone();
        let st = cx.global_mut::<UiSettings>();
        st.push_recent_emoji(&key);
        st.save(&dir);
        match target {
            Some(msg) => {
                if let Some(ch) = self.channel {
                    let b = self.session.read(cx).backend.clone();
                    b.toggle_reaction(cx, ch, msg, e);
                }
                self.picker = None;
                self.focus(window, cx);
            }
            None => {
                let (insert, token) = match e.id {
                    Some(id) => {
                        let name = e.name.clone().unwrap_or_default();
                        (format!(":{name}:"), Some(format!("<{}:{name}:{id}>", if e.animated { "a" } else { "" })))
                    }
                    None => (e.name.clone().unwrap_or_default(), None),
                };
                if let Some(t) = token {
                    if !self.tokens.iter().any(|(l, _)| *l == insert) {
                        self.tokens.push((insert.clone(), t));
                    }
                }
                self.input.update(cx, |s, cx| {
                    s.insert(format!("{insert} "), window, cx);
                    s.focus(window, cx);
                });
            }
        }
        cx.notify();
    }

    // ---- sending ----

    fn can_send(&self, cx: &Context<Self>) -> bool {
        let Some(ch) = self.channel else { return false };
        let s = self.session.read(cx);
        let st = s.store();
        match st.channels.get(&ch) {
            Some(c) if c.guild_id.is_some() => {
                let p = st.permissions(st.me.id, ch);
                let need = if c.kind.is_thread() { perms::SEND_MESSAGES_IN_THREADS } else { perms::SEND_MESSAGES };
                p & need != 0 && p & perms::VIEW_CHANNEL != 0
            }
            Some(_) => true,
            None => false,
        }
    }

    fn slowmode_secs(&self, cx: &Context<Self>) -> u32 {
        let Some(ch) = self.channel else { return 0 };
        let s = self.session.read(cx);
        let st = s.store();
        let Some(c) = st.channels.get(&ch) else { return 0 };
        if c.rate_limit_per_user == 0 {
            return 0;
        }
        let p = st.permissions(st.me.id, ch);
        if p & (perms::MANAGE_MESSAGES | perms::MANAGE_CHANNELS) != 0 && c.guild_id.is_some_and(|g| st.guilds.get(&g).is_some_and(|g| g.owner_id != st.me.id)) {
            // Moderators are exempt. (Owners too, but the demo owner wants to see it.)
            return 0;
        }
        c.rate_limit_per_user
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ch) = self.channel else { return };
        let raw = self.input.read(cx).value().to_string();
        let content = encode(raw.trim(), &self.tokens);
        let backend = self.session.read(cx).backend.clone();
        if let Some(id) = self.editing {
            if content.is_empty() {
                backend.delete(cx, ch, id);
            } else {
                backend.edit(cx, ch, id, content);
            }
            self.editing = None;
            self.tokens.clear();
            let draft = self.drafts.remove(&ch).unwrap_or_default();
            self.set_text(draft, window, cx);
            self.notify_chat(cx);
            return;
        }
        if content.is_empty() && self.uploads.is_empty() {
            return;
        }
        if !self.can_send(cx) {
            return;
        }
        if let Some(until) = self.slow_until
            && Instant::now() < until
        {
            return;
        }
        let (content, silent) = match content.strip_prefix("@silent ") {
            Some(rest) => (rest.to_owned(), true),
            None => (content, false),
        };
        let mut uploads = vec![];
        for u in &self.uploads {
            let bytes: Arc<[u8]> = match &u.src {
                Src::Path(p) => match std::fs::read(p) {
                    Ok(b) => b.into(),
                    Err(e) => {
                        self.session.update(cx, |s, cx| s.emit_error(format!("Couldn't read {}: {e}", p.display()), cx));
                        return;
                    }
                },
                Src::Bytes(b, _) => b.clone(),
            };
            uploads.push(Upload { filename: u.name.clone(), bytes, content_type: content_type(&u.name), spoiler: u.spoiler, description: None });
        }
        let (reply_to, reply_ping) = match self.reply {
            Some((id, ping)) => (Some(id), ping),
            None => (None, false),
        };
        backend.send(cx, ch, SendMessage { content, reply_to, reply_ping, uploads, sticker_ids: vec![], silent });
        cx.emit(MessageSent);
        self.reply = None;
        self.uploads.clear();
        self.tokens.clear();
        self.ac = None;
        self.last_typing = None;
        self.drafts.remove(&ch);
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        let slow = self.slowmode_secs(cx);
        if slow > 0 {
            self.slow_until = Some(Instant::now() + Duration::from_secs(slow as u64));
            self._slow_tick = Some(cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(Duration::from_millis(1000)).await;
                let done = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        let done = this.slow_until.is_none_or(|u| Instant::now() >= u);
                        if done {
                            this.slow_until = None;
                        }
                        done
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }));
        }
        cx.notify();
    }

    // ---- key handling (capture phase, before the textarea) ----

    fn on_enter(&mut self, a: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if a.shift || a.secondary {
            return;
        }
        cx.stop_propagation();
        if let Some(ac) = &self.ac {
            let sel = ac.sel;
            self.accept(sel, window, cx);
            return;
        }
        self.send(window, cx);
    }

    fn on_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ac) = &self.ac {
            cx.stop_propagation();
            let sel = ac.sel;
            self.accept(sel, window, cx);
        }
    }

    fn on_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ac) = &mut self.ac {
            cx.stop_propagation();
            ac.sel = if ac.sel == 0 { ac.items.len() - 1 } else { ac.sel - 1 };
            cx.notify();
            return;
        }
        if self.input.read(cx).value().is_empty() && self.editing.is_none() {
            if let Some(id) = self.last_own_message(cx) {
                cx.stop_propagation();
                self.edit(id, window, cx);
            }
        }
    }

    fn on_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(ac) = &mut self.ac {
            cx.stop_propagation();
            ac.sel = (ac.sel + 1) % ac.items.len();
            cx.notify();
        }
    }

    fn on_escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.ac.take().is_some() {
            cx.notify();
        } else if self.picker.take().is_some() {
            cx.notify();
        } else if self.editing.is_some() {
            self.cancel_edit(window, cx);
        } else if self.reply.take().is_some() {
            cx.notify();
        } else {
            // Like Discord: Esc with nothing to cancel marks the channel read.
            window.dispatch_action(Box::new(MarkRead), cx);
        }
    }

    // ---- rendering ----

    fn bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = pal(cx);
        if self.editing.is_some() {
            return Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(6.))
                    .rounded_t(px(8.))
                    .bg(p.panel)
                    .text_size(px(13.))
                    .child(icons::icon(icons::PENCIL, 14., p.accent))
                    .child(div().flex_1().text_color(p.text_muted).child("Editing message — escape to cancel • enter to save (empty deletes)"))
                    .child(icon_button("cancel-edit", icons::X, 14., p.text_muted, p.hover, "Cancel", cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))))
                    .into_any_element(),
            );
        }
        let (id, ping) = self.reply?;
        let (name, own) = {
            let s = self.session.read(cx);
            let st = s.store();
            let ch = self.channel?;
            let m = st.messages.get(&ch)?.messages.iter().rev().find(|m| m.id == id)?;
            let g = st.channels.get(&ch).and_then(|c| c.guild_id);
            (st.display_name(g, m.author.id), m.author.id == st.me.id)
        };
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .px(px(12.))
                .py(px(6.))
                .rounded_t(px(8.))
                .bg(p.panel)
                .text_size(px(13.))
                .child(div().flex_1().text_color(p.text_muted).child(SharedString::from(format!("Replying to {name}"))))
                .when(!own, |d| {
                    d.child(
                        div()
                            .id("reply-ping")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .cursor_pointer()
                            .font_weight(FontWeight::BOLD)
                            .text_color(if ping { p.link } else { p.text_faint })
                            .child(icons::icon(icons::AT, 14., if ping { p.link } else { p.text_faint }))
                            .child(if ping { "ON" } else { "OFF" })
                            .tooltip(tooltip("Mention the author"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some((_, p)) = &mut this.reply {
                                    *p = !*p;
                                }
                                cx.notify();
                            })),
                    )
                })
                .child(icon_button("cancel-reply", icons::X, 14., p.text_muted, p.hover, "Cancel reply", cx.listener(|this, _, _, cx| {
                    this.reply = None;
                    cx.notify();
                })))
                .into_any_element(),
        )
    }

    fn uploads_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.uploads.is_empty() {
            return None;
        }
        let p = pal(cx);
        let mut row = div().id("uploads").flex().flex_row().gap(px(12.)).p(px(12.)).overflow_x_scroll();
        for (i, u) in self.uploads.iter().enumerate() {
            let preview: AnyElement = if u.image && !u.spoiler {
                match &u.src {
                    Src::Path(path) => img(path.clone()).size_full().object_fit(gpui::ObjectFit::Cover).into_any_element(),
                    Src::Bytes(_, image) => img(image.clone()).size_full().object_fit(gpui::ObjectFit::Cover).into_any_element(),
                }
            } else if u.spoiler {
                div().size_full().bg(p.spoiler).flex().items_center().justify_center().text_size(px(11.)).font_weight(FontWeight::BOLD).child("SPOILER").into_any_element()
            } else {
                div().size_full().flex().items_center().justify_center().child(icons::icon(icons::FILE, 40., p.accent)).into_any_element()
            };
            let size: SharedString = crate::fmt::human_size(u.size).into();
            row = row.child(
                div()
                    .id(("upload", i))
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w(px(176.))
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(p.panel)
                    .child(div().h(px(120.)).w_full().rounded(px(4.)).overflow_hidden().bg(p.chat).child(preview))
                    .child(div().text_size(px(12.)).overflow_hidden().whitespace_nowrap().text_ellipsis().child(SharedString::from(u.name.clone())))
                    .child(div().text_size(px(11.)).text_color(p.text_faint).child(size))
                    .child(
                        div()
                            .absolute()
                            .top(px(-8.))
                            .right(px(-8.))
                            .flex()
                            .flex_row()
                            .rounded(px(4.))
                            .bg(p.elevated)
                            .border_1()
                            .border_color(p.border)
                            .child(icon_button(("spoiler", i), if u.spoiler { icons::EYE_OFF } else { icons::EYE }, 14., if u.spoiler { p.accent } else { p.text_muted }, p.hover, "Mark as spoiler", cx.listener(move |this, _, _, cx| {
                                if let Some(u) = this.uploads.get_mut(i) {
                                    u.spoiler = !u.spoiler;
                                }
                                cx.notify();
                            })))
                            .child(icon_button(("remove", i), icons::TRASH, 14., p.danger, p.hover, "Remove", cx.listener(move |this, _, _, cx| {
                                if i < this.uploads.len() {
                                    this.uploads.remove(i);
                                }
                                cx.notify();
                            }))),
                    ),
            );
        }
        Some(row.into_any_element())
    }

    fn autocomplete(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ac = self.ac.as_ref()?;
        let p = pal(cx);
        let images = self.session.read(cx).images.read(cx);
        let title = match ac.kind {
            AcKind::User => "MEMBERS",
            AcKind::Channel => "TEXT CHANNELS",
            AcKind::Emoji => "EMOJI MATCHING",
        };
        let mut col = div()
            .absolute()
            .bottom_full()
            .left(px(16.))
            .right(px(16.))
            .mb(px(4.))
            .flex()
            .flex_col()
            .p(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.elevated)
            .shadow_lg()
            .occlude()
            .child(div().px(px(8.)).py(px(4.)).text_size(px(11.)).font_weight(FontWeight::BOLD).text_color(p.text_faint).child(title));
        for (i, it) in ac.items.iter().enumerate() {
            let selected = i == ac.sel;
            let icon: Option<AnyElement> = match (&it.icon, ac.kind) {
                (Some(u), _) => Some(match images.get(u) {
                    Some(l) => img(l.image).size(px(24.)).rounded(px(if ac.kind == AcKind::User { 12. } else { 2. })).into_any_element(),
                    None => div().size(px(24.)).rounded_full().bg(p.input).into_any_element(),
                }),
                (None, AcKind::Channel) => Some(icons::icon(icons::HASH, 18., p.text_muted)),
                (None, AcKind::Emoji) => Some(div().w(px(24.)).text_size(px(20.)).child(SharedString::from(it.sub.clone().unwrap_or_default())).into_any_element()),
                (None, AcKind::User) => Some(icons::icon(icons::AT, 18., p.text_muted)),
            };
            let sub = if ac.kind == AcKind::Emoji { None } else { it.sub.clone() };
            col = col.child(
                div()
                    .id(("ac", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .h(px(36.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(p.selected))
                    .hover(|s| s.bg(p.hover))
                    .children(icon)
                    .child(div().flex_1().overflow_hidden().whitespace_nowrap().text_ellipsis().child(SharedString::from(it.label.clone())))
                    .when_some(sub, |d, s| d.child(div().text_size(px(12.)).text_color(p.text_faint).overflow_hidden().whitespace_nowrap().text_ellipsis().max_w(px(260.)).child(SharedString::from(s))))
                    .on_click(cx.listener(move |this, _, window, cx| this.accept(i, window, cx))),
            );
        }
        Some(col.into_any_element())
    }
}

impl Render for Composer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        if self.channel.is_none() {
            return div().into_any_element();
        }
        if !self.can_send(cx) {
            return div()
                .flex_none()
                .mx(px(16.))
                .mb(px(0.))
                .h(px(44.))
                .px(px(16.))
                .flex()
                .items_center()
                .rounded(px(8.))
                .bg(p.input.opacity(0.5))
                .text_color(p.text_faint)
                .child("You do not have permission to send messages in this channel.")
                .into_any_element();
        }
        let slow = self.slowmode_secs(cx);
        let wait = self.slow_until.map(|u| u.saturating_duration_since(Instant::now()).as_secs() + 1).filter(|_| self.slow_until.is_some_and(|u| Instant::now() < u));
        let weak = cx.entity().downgrade();
        let textarea = Textarea::new(&self.input).appearance(false).on_paste(move |item, _window, cx| {
            let images: Vec<gpui::Image> = item.entries().iter().filter_map(|e| if let gpui::ClipboardEntry::Image(i) = e { Some(i.clone()) } else { None }).collect();
            let paths: Vec<PathBuf> = item.entries().iter().filter_map(|e| if let gpui::ClipboardEntry::ExternalPaths(p) = e { Some(p.paths().to_vec()) } else { None }).flatten().collect();
            if images.is_empty() && paths.is_empty() {
                return false;
            }
            let _ = weak.update(cx, |this, cx| {
                for i in &images {
                    this.add_image(i, cx);
                }
                if !paths.is_empty() {
                    for path in paths {
                        if let Ok(meta) = std::fs::metadata(&path)
                            && meta.is_file()
                            && meta.len() <= MAX_UPLOAD
                        {
                            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            let image = content_type(&name).is_some_and(|c| c.starts_with("image/"));
                            this.uploads.push(Pending { name, src: Src::Path(path), size: meta.len(), spoiler: false, image });
                        }
                    }
                    cx.notify();
                }
            });
            true
        });
        let has_top = self.editing.is_some() || self.reply.is_some();
        div()
            .relative()
            .flex_none()
            .flex()
            .flex_col()
            .mx(px(16.))
            .capture_action(cx.listener(Self::on_enter))
            .capture_action(cx.listener(Self::on_tab))
            .capture_action(cx.listener(Self::on_up))
            .capture_action(cx.listener(Self::on_down))
            .capture_action(cx.listener(Self::on_escape))
            .children(self.autocomplete(cx))
            .when_some(self.picker.as_ref().map(|(p, _, _)| p.clone()), |d, picker| {
                d.child(
                    div()
                        .absolute()
                        .bottom_full()
                        .right(px(0.))
                        .mb(px(8.))
                        .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                            if this.picker.take().is_some() {
                                this.picker_closed_at = Some(std::time::Instant::now());
                                this.focus(window, cx);
                                cx.notify();
                            }
                        }))
                        .child(picker),
                )
            })
            .children(self.bar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .rounded_b(px(8.))
                    .when(!has_top, |d| d.rounded_t(px(8.)))
                    .bg(p.input)
                    .children(self.uploads_row(cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(4.))
                            .px(px(8.))
                            .py(px(6.))
                            .child(icon_button("attach", icons::CIRCLE_PLUS, 22., p.text_muted, p.hover, "Upload a file", cx.listener(|this, _, window, cx| this.pick_files(window, cx))))
                            .child(div().flex_1().min_w_0().child(textarea))
                            .child(icon_button("emoji", icons::SMILE, 22., p.text_muted, p.hover, "Emoji", cx.listener(|this, _, window, cx| this.open_picker(None, window, cx)))),
                    ),
            )
            .when(slow > 0, |d| {
                let label: SharedString = match wait {
                    Some(w) => format!("Slowmode: wait {w}s").into(),
                    None => format!("Slowmode is enabled ({slow}s)").into(),
                };
                d.child(div().absolute().right(px(4.)).bottom(px(-20.)).flex().flex_row().items_center().gap(px(4.)).text_size(px(11.)).text_color(p.text_faint).child(icons::icon(icons::ALERT, 11., p.text_faint)).child(label))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers() {
        assert_eq!(trigger("hi @al", 6).map(|t| (t.0, t.1, t.2)), Some((AcKind::User, 3, "al".into())));
        assert_eq!(trigger("#gen", 4).map(|t| t.0), Some(AcKind::Channel));
        assert!(trigger("a:b", 3).is_none(), "colon mid-word");
        assert!(trigger("hi :s", 5).is_none(), "one char emoji query");
        assert_eq!(trigger("hi :sm", 6).map(|t| t.0), Some(AcKind::Emoji));
        assert!(trigger("mail@x", 6).is_none());
        assert!(trigger("@al ice", 7).is_none());
    }

    #[test]
    fn encode_prefers_longest() {
        let t = vec![("@Al".to_owned(), "<@1>".to_owned()), ("@Alice".to_owned(), "<@2>".to_owned())];
        assert_eq!(encode("hi @Alice and @Al", &t), "hi <@2> and <@1>");
    }
}
