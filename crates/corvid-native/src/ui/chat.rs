//! The chat pane: header, virtualized message list (bottom-aligned, tail
//! following, position kept on prepend), typing indicator, composer, and the
//! right panel (members / search / pins).
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::md::MdAction;
use crate::media::{hub::Spec, MediaHub, MediaKey};
use crate::session::{Changes, Session, UiRequest};
use crate::settings::UiSettings;
use crate::theme::pal;
use crate::ui::composer::Composer;
use crate::ui::members::MemberListView;
use crate::ui::widgets::{avatar, channel_icon, icon_button, tooltip};
use corvid_discord::model::{ChannelKind, Emoji, Id, Message};
use gpui::{
    div, list, prelude::*, px, Animation, AnimationExt, AnyElement, Bounds, Context, Entity, ExternalPaths, FocusHandle, FontWeight,
    ListAlignment, ListState, ModifiersChangedEvent, MouseButton, Pixels, SharedString, Task, Window,
};
use gpui_component::input::{Input, InputEvent, InputState};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Left/right gutter of the chat column (rows, dividers, welcome header,
/// composer). List rows are measured without margins: use padding.
pub const GUTTER: f32 = 24.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Row {
    Msg { id: Id, cont: bool },
    Day(i64),
    New,
    Loading,
    Start,
    /// Bottom of a window that stops short of the present (opened around a
    /// search result / reply): visible = fetch the next newer page.
    Newer,
    /// Space between the last message and the composer.
    End,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RowKey(u8, u64, u64);

/// A row to keep the view on across a rebuild: messages by id (their key
/// hash changes with edits and grouping), other rows by exact key.
#[derive(Clone, Copy)]
enum AnchorRef {
    Msg(u64),
    Key(RowKey),
}

impl AnchorRef {
    fn matches(&self, k: &RowKey) -> bool {
        match self {
            AnchorRef::Msg(id) => k.0 == 4 && k.1 == *id,
            AnchorRef::Key(key) => key == k,
        }
    }
}

#[derive(Clone, Debug)]
pub enum MsgAction {
    Reply(Id),
    Edit(Id),
    /// Asks first; Shift held deletes right away (like Discord).
    Delete(Id),
    React(Id, Emoji),
    PickReaction(Id),
    CopyText(Id),
    CopyId(Id),
    CopyLink(Id),
    Pin(Id, bool),
    Retry(Id),
    Discard(Id),
    Forward(Id),
    /// MessageLogger: forget a logged delete / edit history.
    RemoveHistory(Id),
    JumpTo(Id, Id),
    Image { url: String, original: String, width: u32, height: u32 },
    Media(String),
    Download { url: String, filename: String },
    RevealAttachment(Id),
    Md(Id, MdAction),
}

#[derive(Clone, Copy, PartialEq)]
pub enum RightPanel {
    Members,
    Search,
    Pins,
}

pub struct ChatView {
    pub(crate) session: Entity<Session>,
    pub(crate) channel: Option<Id>,
    pub(crate) list: ListState,
    pub(crate) rows: Vec<Row>,
    keys: Vec<RowKey>,
    /// MessageLogger: message rows drawn this frame, flushed to `mark_seen`.
    pending_seen: Vec<Id>,
    /// "Jump to present" / send from a detached window: snap to the end once
    /// the newest page is in.
    want_present: bool,
    /// Row index of each message id (rebuilt with the rows).
    pub(crate) index: HashMap<Id, usize>,
    pub(crate) hovered: Option<Id>,
    pub(crate) revealed: HashMap<Id, HashSet<usize>>,
    pub(crate) revealed_attachments: HashSet<Id>,
    pub(crate) highlight: Option<(Id, Instant)>,
    pub(crate) composer: Entity<Composer>,
    members: Entity<MemberListView>,
    right: RightPanel,
    unread_marker: Option<Id>,
    search: Entity<InputState>,
    results: Option<Vec<Message>>,
    pins: Option<Vec<Message>>,
    last_ack: Option<Instant>,
    typing_tick: Option<Task<()>>,
    /// Inline media players (see `media::hub`).
    pub(crate) media: RefCell<MediaHub>,
    /// Bounds of seek/volume tracks from the last paint: (item, slot).
    pub(crate) media_rects: Rc<RefCell<HashMap<(MediaKey, u8), Bounds<Pixels>>>>,
    /// Fullscreen theater: (item, source aspect).
    pub(crate) theater: Option<(Spec, (u32, u32))>,
    pub(crate) theater_focus: FocusHandle,
    pub(crate) made_fullscreen: bool,
    /// Shift held: the hovered message's toolbar shows every action.
    pub(crate) shift: bool,
    /// Text selection in the message list.
    pub(crate) sel: crate::ui::selection::Selection,
    _media_pump: Task<()>,
    _clock: Task<()>,
    _subs: Vec<gpui::Subscription>,
}

impl ChatView {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let list = ListState::new(0, ListAlignment::Bottom, px(800.));
        list.set_follow_mode(gpui::FollowMode::Tail);
        let composer = cx.new(|cx| Composer::new(session.clone(), window, cx));
        let members = cx.new(|cx| MemberListView::new(session.clone(), cx));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let mut subs = vec![cx.subscribe_in(&session, window, |this, _, ch: &Changes, window, cx| this.on_changes(ch, window, cx))];
        subs.push(cx.subscribe(&composer, |this, _, _: &crate::ui::composer::MessageSent, cx| {
            // Sending shows the present: a detached window reloads first
            // (Backend::send), else just scroll to the end.
            let detached = this.session.read(cx).backend.is_detached_opt(this.channel);
            this.want_present = detached;
            if !detached {
                this.list.scroll_to_end();
                this.list.set_follow_mode(gpui::FollowMode::Tail);
            }
            cx.notify();
        }));
        let images = session.read(cx).images.clone();
        subs.push(cx.observe(&images, |_, _, cx| cx.notify()));
        subs.push(cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.run_search(cx);
            }
        }));
        subs.push(cx.observe_global::<UiSettings>(|this, cx| {
            this.list.remeasure();
            cx.notify();
        }));
        // Clock: "Today at", <t:..:R>, typing expiry. Once a minute.
        let clock = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(60)).await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        });
        // Players ping when a frame/state changes; redraw at most ~60 Hz.
        let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);
        let proxy = crate::media::proxy_mode(&images.read(cx).proxy);
        let media_pump = cx.spawn(async move |this, cx| {
            let mut last = Instant::now() - Duration::from_secs(1);
            while wake_rx.recv().await.is_ok() {
                let since = last.elapsed();
                if since < Duration::from_millis(16) {
                    cx.background_executor().timer(Duration::from_millis(16) - since).await;
                }
                last = Instant::now();
                if this
                    .update(cx, |this, cx| {
                        this.media.borrow_mut().idle_check(Instant::now());
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut this = ChatView {
            media: RefCell::new(MediaHub::mpv(wake_tx, proxy)),
            media_rects: Rc::new(RefCell::new(HashMap::new())),
            theater: None,
            theater_focus: cx.focus_handle(),
            made_fullscreen: false,
            shift: false,
            sel: Default::default(),
            _media_pump: media_pump,
            session,
            channel: None,
            list,
            pending_seen: Vec::new(),
            want_present: false,
            rows: vec![],
            keys: vec![],
            index: HashMap::new(),
            hovered: None,
            revealed: HashMap::new(),
            revealed_attachments: HashSet::new(),
            highlight: None,
            composer,
            members,
            right: RightPanel::Members,
            unread_marker: None,
            search,
            results: None,
            pins: None,
            last_ack: None,
            typing_tick: None,
            _clock: clock,
            _subs: subs,
        };
        this.sync_channel(window, cx);
        this
    }

    fn on_changes(&mut self, ch: &Changes, window: &mut Window, cx: &mut Context<Self>) {
        if ch.nav || ch.all {
            self.sync_channel(window, cx);
        }
        if let Some(c) = self.channel {
            if ch.messages.contains(&c) || ch.all || ch.members || ch.presence {
                self.rebuild(cx);
            }
            if ch.typing.contains(&c) || ch.read_state || ch.voice || ch.channels || ch.settings {
                cx.notify();
            }
        }
    }

    /// The selected channel changed (or might have).
    fn sync_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (nav_ch, highlight) = {
            let s = self.session.read(cx);
            // Forum / media channels show the post list instead.
            let ch = s.nav.channel.filter(|c| s.store().channels.get(c).is_some_and(|c| c.kind.has_messages()));
            (ch, s.nav.highlight)
        };
        if nav_ch != self.channel {
            self.channel = nav_ch;
            self.rows.clear();
            self.keys.clear();
            self.index.clear();
            self.list.reset(0);
            self.list.set_follow_mode(gpui::FollowMode::Tail);
            self.hovered = None;
            self.results = None;
            self.sel.reset();
            self.pins = None;
            // Leaving a channel stops its media (like Discord).
            self.media.borrow_mut().clear();
            self.theater = None;
            if self.right != RightPanel::Members {
                self.right = RightPanel::Members;
            }
            self.unread_marker = nav_ch.and_then(|c| {
                let s = self.session.read(cx);
                let st = s.store();
                if st.is_unread(c) { st.read_states.get(&c).and_then(|r| r.last_message_id) } else { None }
            });
            self.composer.update(cx, |c, cx| c.set_channel(nav_ch, window, cx));
            self.rebuild(cx);
        }
        if let Some((c, m)) = highlight
            && Some(c) == self.channel
        {
            self.rebuild(cx);
            if let Some(ix) = self.index.get(&m).copied() {
                self.list.scroll_to_reveal_item(ix);
                self.highlight = Some((m, Instant::now()));
                self.session.update(cx, |s, _| s.nav.highlight = None);
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_millis(2200)).await;
                    let _ = this.update(cx, |this, cx| {
                        this.highlight = None;
                        cx.notify();
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    fn msg_version(m: &Message, cont: bool) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        m.content.len().hash(&mut h);
        m.edited_timestamp.hash(&mut h);
        for r in &m.reactions {
            r.count.hash(&mut h);
            r.me.hash(&mut h);
            r.emoji.name.hash(&mut h);
        }
        m.local.deleted_at.hash(&mut h);
        m.local.edits.len().hash(&mut h);
        m.local.pending.hash(&mut h);
        m.local.failed.hash(&mut h);
        m.attachments.len().hash(&mut h);
        m.embeds.len().hash(&mut h);
        m.pinned.hash(&mut h);
        cont.hash(&mut h);
        h.finish()
    }

    /// Recompute rows from the store and splice the list so the scroll
    /// position survives prepends/appends and only changed rows re-measure.
    pub(crate) fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.channel else { return };
        let editing = self.composer.read(cx).editing();
        let detached;
        let (rows, keys) = {
            let session = self.session.read(cx);
            let s = session.store();
            let mut rows = vec![];
            let mut keys = vec![];
            let Some(cm) = s.messages.get(&c) else {
                self.rows.clear();
                self.keys.clear();
                self.list.reset(0);
                return;
            };
            if cm.has_more_before {
                rows.push(Row::Loading);
                keys.push(RowKey(1, 0, 0));
            } else {
                rows.push(Row::Start);
                keys.push(RowKey(2, 0, 0));
            }
            let mut prev: Option<&Message> = None;
            let last_id = cm.messages.back().map(|m| m.id);
            for m in &cm.messages {
                let ms = m.created_ms() as i64;
                let new_day = prev.is_none_or(|p| !crate::fmt::same_day(p.created_ms() as i64, ms));
                if new_day {
                    rows.push(Row::Day(ms));
                    keys.push(RowKey(3, ms as u64 / 86_400_000, 0));
                }
                let cont = !new_day
                    && !m.is_system()
                    && m.kind != 19
                    && m.message_snapshots.is_empty()
                    && prev.is_some_and(|p| {
                        p.author.id == m.author.id && !p.is_system() && ms - (p.created_ms() as i64) < 7 * 60_000 && p.local.deleted_at.is_none() == m.local.deleted_at.is_none()
                    });
                let mut v = Self::msg_version(m, cont);
                if editing == Some(m.id) {
                    v ^= 0x5555;
                }
                rows.push(Row::Msg { id: m.id, cont });
                keys.push(RowKey(4, m.id.0, v));
                if Some(m.id) == self.unread_marker && Some(m.id) != last_id {
                    rows.push(Row::New);
                    keys.push(RowKey(5, 0, 0));
                }
                prev = Some(m);
            }
            if cm.has_more_after {
                rows.push(Row::Newer);
                keys.push(RowKey(7, 0, 0));
            }
            detached = cm.has_more_after;
            rows.push(Row::End);
            keys.push(RowKey(6, 0, 0));
            (rows, keys)
        };
        // A detached window must not chase its tail: each newer page would
        // scroll straight to the next "load newer" row.
        if detached && !self.want_present {
            self.list.set_follow_mode(gpui::FollowMode::Normal);
        }
        let snap = self.want_present && !detached;
        if snap {
            self.want_present = false;
        }
        // What the view is anchored on, to put it back after the splice.
        // gpui moves the anchor to the start of a spliced range when the
        // anchored row is inside it: one splice covers prefix..suffix, so a
        // page that also trims the other end of the window (>1000 messages),
        // a grouping change on the first old message after a prepend, or an
        // edit of the top message used to jump the view somewhere else.
        let anchor = self.scroll_anchor();
        // Diff: common prefix + suffix, splice the middle.
        let old = &self.keys;
        let pre = old.iter().zip(keys.iter()).take_while(|(a, b)| a == b).count();
        let max_suf = old.len().min(keys.len()) - pre;
        let suf = old.iter().rev().zip(keys.iter().rev()).take(max_suf).take_while(|(a, b)| a == b).count();
        if old.is_empty() {
            self.list.reset(keys.len());
        } else if pre != old.len() || pre != keys.len() {
            self.list.splice(pre..old.len() - suf, keys.len() - pre - suf);
        }
        self.index = rows.iter().enumerate().filter_map(|(i, r)| if let Row::Msg { id, .. } = r { Some((*id, i)) } else { None }).collect();
        self.rows = rows;
        self.keys = keys;
        if snap {
            self.list.scroll_to_end();
            self.list.set_follow_mode(gpui::FollowMode::Tail);
        } else if let Some((r, offset)) = anchor
            && let Some(ix) = self.keys.iter().position(|k| r.matches(k))
        {
            let to = gpui::ListOffset { item_ix: ix, offset_in_item: offset };
            let now = self.list.logical_scroll_top();
            if now.item_ix != to.item_ix || now.offset_in_item != to.offset_in_item {
                self.list.scroll_to(to);
            }
        }
        cx.notify();
    }

    /// The row the scrolled-up view is anchored on (None at the bottom:
    /// tail following handles that). The "load older" row maps to the first
    /// message under it, so after a prepend the view stays on what it was
    /// showing instead of sitting on the loading row, loading page after page.
    fn scroll_anchor(&self) -> Option<(AnchorRef, Pixels)> {
        let top = self.list.logical_scroll_top();
        let key = *self.keys.get(top.item_ix)?;
        match key.0 {
            1 => self.keys[top.item_ix..].iter().find(|k| k.0 == 4).map(|k| (AnchorRef::Msg(k.1), px(0.))),
            4 => Some((AnchorRef::Msg(key.1), top.offset_in_item)),
            _ => Some((AnchorRef::Key(key), top.offset_in_item)),
        }
    }

    pub fn act(&mut self, a: MsgAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ch) = self.channel else { return };
        let backend = self.session.read(cx).backend.clone();
        match a {
            MsgAction::Reply(id) => self.composer.update(cx, |c, cx| c.reply_to(id, window, cx)),
            MsgAction::Forward(id) => self.session.update(cx, |_, cx| cx.emit(UiRequest::Forward { channel: ch, message: id })),
            MsgAction::Edit(id) => self.composer.update(cx, |c, cx| c.edit(id, window, cx)),
            MsgAction::Delete(id) => {
                if window.modifiers().shift {
                    backend.delete(cx, ch, id);
                } else {
                    self.confirm_delete(ch, id, window, cx);
                }
            }
            MsgAction::React(id, e) => backend.toggle_reaction(cx, ch, id, e),
            MsgAction::PickReaction(id) => self.composer.update(cx, |c, cx| c.open_reaction_picker(id, window, cx)),
            MsgAction::CopyText(id) => {
                let t = self.message(id, cx).map(|m| m.content).unwrap_or_default();
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(t));
            }
            MsgAction::CopyId(id) => cx.write_to_clipboard(gpui::ClipboardItem::new_string(id.to_string())),
            MsgAction::CopyLink(id) => {
                let g = self.session.read(cx).nav.guild.map(|g| g.to_string()).unwrap_or_else(|| "@me".into());
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(format!("https://discord.com/channels/{g}/{ch}/{id}")));
            }
            MsgAction::Pin(id, p) => backend.pin(cx, ch, id, p),
            MsgAction::Retry(id) => backend.retry(cx, ch, id),
            MsgAction::Discard(id) => backend.discard_local(ch, id),
            MsgAction::RemoveHistory(id) => backend.remove_history(cx, ch, id),
            MsgAction::JumpTo(c, m) => self.session.update(cx, |s, cx| s.jump_to(c, m, cx)),
            MsgAction::Image { url, original, width, height } => {
                self.session.update(cx, |_, cx| cx.emit(UiRequest::Lightbox { url, original, width, height }))
            }
            MsgAction::Media(url) => crate::session::open_media(&url, cx),
            MsgAction::Download { url, filename } => self.download(url, filename, cx),
            MsgAction::RevealAttachment(id) => {
                self.revealed_attachments.insert(id);
                cx.notify();
            }
            MsgAction::Md(msg, md) => match md {
                MdAction::OpenUrl { url, masked } => {
                    if masked {
                        self.session.update(cx, |_, cx| cx.emit(UiRequest::ConfirmUrl(url)));
                    } else {
                        cx.open_url(&url);
                    }
                }
                MdAction::RevealSpoiler(i) => {
                    self.revealed.entry(msg).or_default().insert(i);
                    cx.notify();
                }
                // Mentions and author names open the profile (Message is there).
                MdAction::User(u) => self.session.update(cx, |s, cx| {
                    let guild = s.nav.guild;
                    cx.emit(UiRequest::Profile { user: u, guild });
                }),
                MdAction::Channel(c) => self.session.update(cx, |s, cx| s.select_channel(c, cx)),
                MdAction::Copy(t) => cx.write_to_clipboard(gpui::ClipboardItem::new_string(t)),
            },
        }
    }

    /// Discord's "Delete Message" confirmation (Shift+click skips it).
    fn confirm_delete(&mut self, ch: Id, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_component::button::ButtonVariant;
        use gpui_component::WindowExt;
        let preview: SharedString = self.message(id, cx).map(|m| m.content.chars().take(300).collect::<String>()).unwrap_or_default().into();
        let backend = self.session.read(cx).backend.clone();
        window.open_alert_dialog(cx, move |a, _, _| {
            let backend = backend.clone();
            a.title("Delete Message")
                .description(if preview.is_empty() { SharedString::from("Are you sure you want to delete this message?") } else { SharedString::from(format!("Are you sure you want to delete this message?\n\n{preview}")) })
                .confirm()
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    backend.delete(cx, ch, id);
                    true
                })
        });
    }

    pub(crate) fn message(&self, id: Id, cx: &gpui::App) -> Option<Message> {
        let c = self.channel?;
        let session = self.session.read(cx);
        let s = session.store();
        let cm = s.messages.get(&c)?;
        cm.messages.iter().rev().find(|m| m.id == id).cloned()
    }

    fn download(&mut self, url: String, filename: String, cx: &mut Context<Self>) {
        let demo = self.session.read(cx).backend.is_demo();
        if demo {
            self.session.update(cx, |s, cx| s.emit_error(format!("Demo mode: {filename} would be saved to ~/Downloads (nothing is fetched in demo mode)."), cx));
            return;
        }
        let w = self.session.downgrade();
        cx.spawn(async move |this, cx| {
            let agent = this.update(cx, |this, cx| this.session.read(cx).images.read(cx).agent.clone()).ok();
            let Some(agent) = agent else { return };
            let res = cx.background_spawn(async move { crate::ui::message::download_file(&agent, &url, &filename) }).await;
            let msg = match res {
                Ok(p) => format!("Saved {}", p.display()),
                Err(e) => format!("Download failed: {e}"),
            };
            if let Some(s) = w.upgrade() {
                let _ = s.update(cx, |s, cx| s.emit_error(msg, cx));
            }
        })
        .detach();
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).value().trim().to_owned();
        if q.is_empty() {
            self.results = None;
            self.right = RightPanel::Members;
            cx.notify();
            return;
        }
        self.right = RightPanel::Search;
        let (backend, guild, channel) = {
            let s = self.session.read(cx);
            (s.backend.clone(), s.nav.guild, self.channel)
        };
        self.results = Some(vec![]);
        let this = cx.entity().downgrade();
        backend.search(
            cx,
            guild,
            if guild.is_none() { channel } else { None },
            q,
            Box::new(move |res, cx| {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(r) => this.results = Some(r),
                        Err(e) => {
                            this.results = Some(vec![]);
                            this.session.update(cx, |s, cx| s.emit_error(format!("Search: {e}"), cx));
                        }
                    }
                    cx.notify();
                });
            }),
        );
        cx.notify();
    }

    fn toggle_pins(&mut self, cx: &mut Context<Self>) {
        if self.right == RightPanel::Pins {
            self.right = RightPanel::Members;
            cx.notify();
            return;
        }
        self.right = RightPanel::Pins;
        let Some(ch) = self.channel else { return };
        let backend = self.session.read(cx).backend.clone();
        self.pins = Some(vec![]);
        let this = cx.entity().downgrade();
        backend.pinned_messages(
            cx,
            ch,
            Box::new(move |res, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.pins = Some(res.unwrap_or_default());
                    cx.notify();
                });
            }),
        );
        cx.notify();
    }

    pub fn page(&mut self, up: bool) {
        let h = self.list.viewport_bounds().size.height;
        // Bottom-aligned at the tail, the logical top is "past the end", so
        // scroll_by counts from the bottom edge: add a viewport.
        let at_end = self.list.logical_scroll_top().item_ix >= self.list.item_count();
        let extra = if up && at_end { h } else { px(0.) };
        self.list.scroll_by(if up { -(h * 0.85 + extra) } else { h * 0.85 });
    }

    pub fn jump_to_present(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = self.channel {
            let backend = self.session.read(cx).backend.clone();
            self.want_present = backend.is_detached(c);
            backend.jump_to_present(cx, c);
        }
        self.list.scroll_to_end();
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        cx.notify();
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| c.focus(window, cx));
    }

    pub fn toggle_members(&mut self, cx: &mut Context<Self>) {
        if self.right != RightPanel::Members {
            self.right = RightPanel::Members;
        } else {
            let dir = self.session.read(cx).backend.data_dir.clone();
            let s = cx.global_mut::<UiSettings>();
            s.show_member_list = !s.show_member_list;
            s.save(&dir);
        }
        cx.notify();
    }

    /// Record a drawn message row (seen-only policy); one flush per frame.
    fn note_seen(&mut self, id: Id, cx: &mut Context<Self>) {
        let first = self.pending_seen.is_empty();
        self.pending_seen.push(id);
        if first {
            let this = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = this.update(cx, |v, cx| {
                    let ids = std::mem::take(&mut v.pending_seen);
                    if let Some(c) = v.channel {
                        let backend = v.session.read(cx).backend.clone();
                        backend.mark_seen(cx, c, &ids);
                    }
                });
            });
        }
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let Some(row) = self.rows.get(ix).copied() else { return div().into_any_element() };
        match row {
            Row::Loading => {
                // Visible top row: fetch older messages.
                if let Some(c) = self.channel {
                    let (backend, first) = {
                        let s = self.session.read(cx);
                        let first = s.store().messages.get(&c).and_then(|cm| if cm.loading { None } else { cm.messages.front().map(|m| m.id) });
                        (s.backend.clone(), first)
                    };
                    if let Some(first) = first {
                        cx.defer(move |cx| backend.load_messages(cx, c, Some(first)));
                    }
                }
                div()
                    .w_full()
                    .h(px(64.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(p.text_faint)
                    .child(
                        div().size(px(8.)).rounded_full().bg(p.text_faint).with_animation(
                            "loading-dot",
                            Animation::new(Duration::from_millis(900)).repeat().with_easing(gpui::pulsating_between(0.2, 1.0)),
                            |d, t| d.opacity(t),
                        ),
                    )
                    .child("Loading older messages…")
                    .into_any_element()
            }
            Row::Start => self.render_start(cx),
            Row::End => div().w_full().h(px(20.)).into_any_element(),
            Row::Newer => {
                if let Some(c) = self.channel {
                    let backend = self.session.read(cx).backend.clone();
                    cx.defer(move |cx| backend.load_newer(cx, c));
                }
                div().w_full().h(px(48.)).flex().items_center().justify_center().text_color(p.text_faint).child("Loading newer messages\u{2026}").into_any_element()
            }
            Row::Day(ms) => div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .mx(px(GUTTER))
                .pt(px(20.))
                .pb(px(4.))
                .child(div().flex_1().h(px(1.)).bg(p.divider))
                .child(div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.text_faint).child(SharedString::from(crate::fmt::day_label(ms))))
                .child(div().flex_1().h(px(1.)).bg(p.divider))
                .into_any_element(),
            Row::New => div()
                .relative()
                .w_full()
                .px(px(GUTTER))
                .child(div().flex()
                .flex_row()
                .items_center()
                .w_full()
                .py(px(6.))
                .child(div().flex_1().h(px(1.)).bg(p.new_divider))
                .child(div().px(px(4.)).rounded(px(3.)).bg(p.new_divider).text_color(p.badge_fg).text_size(px(10.)).font_weight(FontWeight::BOLD).child("NEW")))
                .into_any_element(),
            Row::Msg { id, cont } => {
                self.note_seen(id, cx);
                self.render_message(id, cont, window, cx)
            }
        }
    }

    fn render_start(&self, cx: &Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let Some(c) = self.channel.and_then(|c| s.channels.get(&c)) else { return div().into_any_element() };
        let name = s.channel_name(c.id);
        let (title, sub) = if c.kind.is_private() {
            (name.clone(), format!("This is the beginning of your direct message history with {name}."))
        } else {
            (format!("Welcome to #{name}!"), format!("This is the start of the #{name} channel."))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px(px(GUTTER))
            .pt(px(32.))
            .pb(px(8.))
            .child(div().size(px(68.)).rounded_full().bg(p.input).flex().items_center().justify_center().child(icons::icon(channel_icon(c.kind), 40., p.text)))
            .child(div().text_size(px(30.)).font_weight(FontWeight::BOLD).text_color(p.header).child(SharedString::from(title)))
            .child(div().text_color(p.text_muted).child(SharedString::from(sub)))
            .into_any_element()
    }

    fn header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let Some(c) = self.channel.and_then(|c| s.channels.get(&c)).cloned() else {
            return div().h(px(48.)).into_any_element();
        };
        let name: SharedString = s.channel_name(c.id).into();
        let topic = c.topic.as_ref().map(|t| SharedString::from(crate::md::plain(&session.md.text(t).blocks, &s, c.guild_id).replace('\n', " ")));
        let images = session.images.read(cx);
        let icon: AnyElement = match c.kind {
            ChannelKind::Dm => {
                let u = c.recipient_ids.first().copied().unwrap_or_default();
                let user = s.users.get(&u).cloned().unwrap_or_default();
                let st = s.presences.get(&u).map(|x| x.status).unwrap_or_default();
                avatar(images, &p, &user, 24., Some(st), p.chat, false)
            }
            k => icons::icon(channel_icon(k), 22., p.text_faint),
        };
        let parent = c.kind.is_thread().then(|| c.parent_id.map(|x| s.channel_name(x))).flatten();
        // A DM call going on here (someone in it).
        let ongoing = c.kind.is_private() && !s.voice_members(c.id).is_empty();
        drop(s);
        let show_members = cx.global::<UiSettings>().show_member_list && self.right == RightPanel::Members;
        let private = c.kind.is_private();
        let guild = c.guild_id;
        let cid = c.id;
        let in_call = session.voice.channel == Some(cid);
        let w_call = self.session.downgrade();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .h(px(48.))
            .flex_none()
            .px(px(16.))
            .border_b_1()
            .border_color(p.rail)
            .child(icon)
            .when_some(parent, |d, parent| d.child(div().text_color(p.text_muted).child(SharedString::from(parent))).child(icons::icon(icons::CHEVRON_RIGHT, 14., p.text_faint)))
            .child(div().flex_none().font_weight(FontWeight::BOLD).text_color(p.header).child(name))
            .when_some(topic, |d, t| {
                d.child(div().w(px(1.)).h(px(24.)).bg(p.divider).mx(px(4.)))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(14.)).text_color(p.text_muted).child(t))
            })
            .child(div().flex_1())
            .when(private, |d| {
                if in_call {
                    d.child(icon_button("call", icons::PHONE, 20., p.success, p.hover, "Show Call", move |_, _, cx| {
                        if let Some(s) = w_call.upgrade() {
                            s.update(cx, |s, cx| s.show_call(true, cx));
                        }
                    }))
                } else if ongoing {
                    d.child(
                        div()
                            .id("join-call")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .bg(p.success)
                            .text_color(p.badge_fg)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.85))
                            .child(icons::icon(icons::PHONE, 16., p.badge_fg))
                            .child("Join Call")
                            .on_click(move |_, _, cx| {
                                if let Some(s) = w_call.upgrade() {
                                    s.update(cx, |s, cx| s.start_call(cid, cx));
                                }
                            }),
                    )
                } else {
                    d.child(icon_button("call", icons::PHONE, 20., p.text_muted, p.hover, "Start Voice Call", move |_, _, cx| {
                        if let Some(s) = w_call.upgrade() {
                            s.update(cx, |s, cx| s.start_call(cid, cx));
                        }
                    }))
                }
            })
            .child(icon_button("pins", icons::PIN, 20., if self.right == RightPanel::Pins { p.text } else { p.text_muted }, p.hover, "Pinned Messages", cx.listener(|this, _, _, cx| this.toggle_pins(cx))))
            .when(guild.is_some() || c.kind == ChannelKind::GroupDm, |d| {
                d.child(icon_button("members", icons::USERS, 20., if show_members { p.text } else { p.text_muted }, p.hover, "Member List (Ctrl+U)", cx.listener(|this, _, _, cx| this.toggle_members(cx))))
            })
            .child(div().w(px(180.)).child(Input::new(&self.search).cleanable(true)))
            .into_any_element()
    }

    fn typing_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let Some(c) = self.channel else { return div().into_any_element() };
        let names: Vec<String> = {
            let session = self.session.read(cx);
            let s = session.store();
            let g = s.channels.get(&c).and_then(|x| x.guild_id);
            let mut v: Vec<String> = s.typing_users(c, crate::fmt::now_ms() as u64).into_iter().map(|u| s.display_name(g, u)).collect();
            v.sort();
            v
        };
        if names.is_empty() {
            self.typing_tick = None;
            return div().h(px(24.)).flex_none().into_any_element();
        }
        // Typing entries expire silently: look again in a second.
        if self.typing_tick.is_none() {
            self.typing_tick = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(1000)).await;
                let _ = this.update(cx, |this, cx| {
                    this.typing_tick = None;
                    cx.notify();
                });
            }));
        }
        let text = match names.len() {
            1 => format!("{} is typing…", names[0]),
            2 => format!("{} and {} are typing…", names[0], names[1]),
            3 => format!("{}, {} and {} are typing…", names[0], names[1], names[2]),
            _ => "Several people are typing…".into(),
        };
        let bold: Vec<std::ops::Range<usize>> = names.iter().take(3).filter_map(|n| text.find(n.as_str()).map(|i| i..i + n.len())).collect();
        let hl = bold.into_iter().map(|r| (r, gpui::HighlightStyle { font_weight: Some(FontWeight::BOLD), color: Some(p.text), ..Default::default() }));
        let mut dots = div().flex().flex_row().gap(px(3.)).items_center();
        for i in 0..3usize {
            dots = dots.child(div().size(px(5.)).rounded_full().bg(p.text_muted).with_animation(
                ("typing-dot", i),
                Animation::new(Duration::from_millis(1200)).repeat().with_easing(move |t| {
                    let phase = (t - i as f32 * 0.18).rem_euclid(1.0);
                    if phase < 0.5 { 0.35 + phase * 1.3 } else { 1.0 - (phase - 0.5) * 1.3 }
                }),
                |d, t| d.opacity(t),
            ));
        }
        div()
            .h(px(24.))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .px(px(GUTTER))
            .text_size(px(13.))
            .text_color(p.text_muted)
            .child(dots)
            .child(gpui::StyledText::new(SharedString::from(text)).with_highlights(hl))
            .into_any_element()
    }

    fn side_list(&self, title: &str, msgs: &[Message], cx: &Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let h24 = cx.global::<UiSettings>().clock_24h;
        let mut col = div().flex().flex_col().gap(px(8.)).p(px(12.));
        if msgs.is_empty() {
            col = col.child(div().text_color(p.text_faint).child("Nothing here."));
        }
        for m in msgs.iter().take(50) {
            let (c, id) = (m.channel_id, m.id);
            let name: SharedString = s.display_name(m.guild_id, m.author.id).into();
            let where_: SharedString = format!("#{} · {}", s.channel_name(c), crate::fmt::message_time(m.created_ms() as i64, h24)).into();
            let text: SharedString = m.content.chars().take(240).collect::<String>().into();
            col = col.child(
                div()
                    .id(("res", id.0))
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(p.chat)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .child(avatar(images, &p, &m.author, 32., None, p.chat, false))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().flex().flex_row().gap_2().child(div().font_weight(FontWeight::SEMIBOLD).child(name)).child(div().text_size(px(11.)).text_color(p.text_faint).child(where_)))
                            .child(div().text_size(px(14.)).child(text)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.act(MsgAction::JumpTo(c, id), window, cx))),
            );
        }
        div()
            .flex()
            .flex_col()
            .w(px(340.))
            .h_full()
            .flex_none()
            .bg(p.panel)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(40.))
                    .px(px(12.))
                    .border_b_1()
                    .border_color(p.divider)
                    .child(div().flex_1().font_weight(FontWeight::BOLD).child(SharedString::from(title.to_owned())))
                    .child(icon_button("close-side", icons::X, 16., p.text_muted, p.hover, "Close", cx.listener(|this, _, _, cx| {
                        this.right = RightPanel::Members;
                        cx.notify();
                    }))),
            )
            .child(div().id("side-scroll").overflow_y_scroll().flex_1().min_h_0().child(col))
            .into_any_element()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        // Media: act on what the previous draw painted (pause/destroy
        // off-screen players, start visible gifvs).
        self.media.get_mut().begin_draw();
        self.media_rects.borrow_mut().clear();
        self.sel_begin_frame();
        let Some(c) = self.channel else {
            return div().flex_1().h_full().bg(p.chat).into_any_element();
        };
        // Mark read when we're at the bottom of a focused window.
        let at_bottom = self.list.is_following_tail() || self.list.is_scrolled_to_end().unwrap_or(true);
        let (unread, active) = {
            let s = self.session.read(cx);
            (s.store().is_unread(c) || s.store().mention_count(c) > 0, s.window_active)
        };
        if at_bottom && active && unread && self.last_ack.is_none_or(|t| t.elapsed() > Duration::from_millis(800)) {
            self.last_ack = Some(Instant::now());
            let backend = self.session.read(cx).backend.clone();
            cx.defer(move |cx| backend.ack(cx, c));
        }
        let scrolled_up = !at_bottom || self.session.read(cx).backend.is_detached_opt(self.channel);
        let right = match self.right {
            RightPanel::Members if cx.global::<UiSettings>().show_member_list => Some(self.members.clone().into_any_element()),
            RightPanel::Members => None,
            RightPanel::Search => Some(self.side_list("Search results", self.results.as_deref().unwrap_or(&[]), cx)),
            RightPanel::Pins => Some(self.side_list("Pinned messages", self.pins.as_deref().unwrap_or(&[]), cx)),
        };
        let list_el = list(self.list.clone(), cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx))).size_full();
        let composer = self.composer.clone();
        let composer2 = self.composer.clone();
        let theater = self.theater_overlay(window, cx);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.chat)
            // Shift expands the hovered message's toolbar; this sits on the
            // focus path whenever the composer (or anything in chat) has focus.
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, cx| this.set_shift(ev.modifiers.shift, cx)))
            // Ctrl+C copies selected message text first (the composer keeps focus).
            .capture_action(cx.listener(|this, _: &gpui_component::input::Copy, _, cx| {
                if this.copy_selection(cx) {
                    cx.stop_propagation();
                }
            }))
            // Keys that edit or select in the composer end the message selection.
            .capture_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| this.sel_key(ev, cx)))
            .child(self.header(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("chat-col")
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(p.accent.opacity(0.08)))
                            .on_drop(move |paths: &ExternalPaths, window, cx| {
                                let paths = paths.paths().to_vec();
                                composer.update(cx, |c, cx| c.add_paths(paths, window, cx));
                            })
                            .child(div()
                                .relative()
                                .flex_1()
                                .min_h_0()
                                // Text selection: presses here, drags tracked window-wide.
                                .on_mouse_down(MouseButton::Left, cx.listener(Self::sel_mouse_down))
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.clear_selection(cx)))
                                .child(self.sel_layer(cx))
                                .child(list_el).when(scrolled_up, |d| {
                                d.child(
                                    div()
                                        .id("jump-present")
                                        .absolute()
                                        .bottom(px(8.))
                                        .left(px(GUTTER))
                                        .right(px(GUTTER))
                                        .h(px(32.))
                                        .px(px(12.))
                                        .rounded(px(6.))
                                        .bg(p.accent)
                                        .text_color(p.accent_fg)
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .cursor_pointer()
                                        .child(div().flex_1().child("You're viewing older messages"))
                                        .child(div().flex().flex_row().items_center().gap_1().child("Jump to present").child(icons::icon(icons::ARROW_DOWN, 14., p.accent_fg)))
                                        .on_click(cx.listener(|this, _, _, cx| this.jump_to_present(cx))),
                                )
                            }))
                            // The composer insets itself 16 px; line it up with the gutter.
                            .child(div().px(px(GUTTER - 16.)).child(composer2))
                            .child(self.typing_bar(cx)),
                    )
                    .children(right),
            )
            .children(theater)
            .into_any_element()
    }
}

impl ChatView {
    pub(crate) fn set_shift(&mut self, shift: bool, cx: &mut Context<Self>) {
        if self.shift != shift {
            self.shift = shift;
            if self.hovered.is_some() {
                cx.notify();
            }
        }
    }

    /// Players running now (tests / diagnostics).
    #[cfg(test)]
    pub fn media_players(&self) -> usize {
        self.media.borrow().len()
    }
}

pub fn tooltip_text(s: &str) -> impl Fn(&mut Window, &mut gpui::App) -> gpui::AnyView + 'static {
    tooltip(s.to_owned())
}
