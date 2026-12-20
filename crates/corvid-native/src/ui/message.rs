//! One message row: header, reply preview, markdown body, logger history,
//! attachments, embeds, stickers, reactions, hover toolbar and context menu.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::images::{fit, sized, Images};
use crate::md::{self, MdCtx};
use crate::media::hub::Spec;
use crate::media::ui::{source, MediaCtx};
use crate::media::{Kind, MediaKey};
use crate::settings::UiSettings;
use crate::theme::{pal, rgb_u32, Pal};
use crate::ui::chat::{ChatView, MsgAction, GUTTER};
use crate::ui::widgets::{avatar, icon_button, tooltip};
use corvid_discord::model::{perms, Attachment, Embed, Emoji, Id, Message, StickerItem};
use corvid_discord::Store;
use gpui::{div, img, prelude::*, px, AnyElement, App, ClickEvent, Context, FontWeight, MouseMoveEvent, ObjectFit, SharedString, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_component::ActiveTheme;
use std::cell::Cell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

pub fn download_file(agent: &Option<ureq::Agent>, url: &str, filename: &str) -> Result<PathBuf, String> {
    crate::images::download(agent, url, filename)
}

const MAX_W: f32 = 550.;
const MAX_H: f32 = 350.;
/// Discord's attachment flag for voice messages.
const IS_VOICE_MESSAGE: u64 = 1 << 13;

fn is_voice_message(a: &Attachment) -> bool {
    a.flags & IS_VOICE_MESSAGE != 0 || a.waveform.is_some() && a.is_audio()
}

fn sticker_url(st: &StickerItem) -> String {
    match st.format_type {
        // APNG: passthrough keeps the animation (otherwise a still PNG).
        2 => format!("https://media.discordapp.net/stickers/{}.png?size=320&passthrough=true", st.id),
        _ => st.url(),
    }
}

fn find<'a>(s: &'a Store, channel: Id, id: Id) -> Option<&'a Message> {
    let cm = s.messages.get(&channel)?;
    match cm.messages.binary_search_by_key(&id, |m| m.id) {
        Ok(i) => cm.messages.get(i),
        Err(_) => cm.messages.iter().rev().find(|m| m.id == id),
    }
}

/// Which actions a message offers (shared by toolbar, "more" and context menu).
#[derive(Clone, Copy)]
struct Caps {
    own: bool,
    manage: bool,
    pinned: bool,
    local: bool,
    text: bool,
    /// MessageLogger kept a delete or edits for it.
    logged: bool,
    /// Deleted on Discord (only kept by the logger): read-only.
    deleted: bool,
}

fn menu_items(menu: PopupMenu, id: Id, caps: Caps, media: &[String], act: Rc<dyn Fn(MsgAction, &mut Window, &mut App)>) -> PopupMenu {
    let item = |label: &'static str, a: MsgAction| {
        let act = act.clone();
        PopupMenuItem::new(label).on_click(move |_, window, cx| act(a.clone(), window, cx))
    };
    let mut m = menu;
    for (i, url) in media.iter().enumerate() {
        let act = act.clone();
        let a = MsgAction::Media(url.clone());
        let label: SharedString = if media.len() == 1 { "Open in mpv".into() } else { format!("Open Media {} in mpv", i + 1).into() };
        m = m.item(PopupMenuItem::new(label).on_click(move |_, window, cx| act(a.clone(), window, cx)));
    }
    if !media.is_empty() {
        m = m.separator();
    }
    if !caps.local && !caps.deleted {
        m = m.item(item("Add Reaction", MsgAction::PickReaction(id))).item(item("Reply", MsgAction::Reply(id))).item(item("Forward", MsgAction::Forward(id)));
        if caps.own && caps.text {
            m = m.item(item("Edit Message", MsgAction::Edit(id)));
        }
        if caps.manage {
            m = m.item(item(if caps.pinned { "Unpin Message" } else { "Pin Message" }, MsgAction::Pin(id, !caps.pinned)));
        }
        m = m.separator();
    }
    if caps.text {
        m = m.item(item("Copy Text", MsgAction::CopyText(id)));
    }
    if !caps.local {
        m = m.item(item("Copy Message Link", MsgAction::CopyLink(id))).item(item("Copy Message ID", MsgAction::CopyId(id)));
    }
    if caps.local {
        m = m.item(item("Retry", MsgAction::Retry(id))).item(item("Discard", MsgAction::Discard(id)));
    } else if (caps.own || caps.manage) && !caps.deleted {
        m = m.separator().item(item("Delete Message", MsgAction::Delete(id)));
    }
    if caps.logged {
        m = m.separator().item(item("Remove Message History", MsgAction::RemoveHistory(id)));
    }
    m
}

impl ChatView {
    fn on(&self, a: MsgAction, cx: &Context<Self>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _, window, cx| this.act(a.clone(), window, cx))
    }

    pub(crate) fn on_msg(&self, a: MsgAction, cx: &Context<Self>) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        self.on(a, cx)
    }

    fn actor(&self, cx: &Context<Self>) -> Rc<dyn Fn(MsgAction, &mut Window, &mut App)> {
        let weak = cx.entity().downgrade();
        Rc::new(move |a, window, cx| {
            let _ = weak.update(cx, |this, cx| this.act(a, window, cx));
        })
    }

    pub(crate) fn render_message(&mut self, id: Id, cont: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let Some(ch) = self.channel else { return div().into_any_element() };
        let settings = cx.global::<UiSettings>();
        let (font, compact, h24, anim_hover) = (settings.font_size, settings.compact, settings.clock_24h, settings.animate_avatars_on_hover);
        let (autoplay_setting, nitro) = (settings.autoplay_gifs, settings.fake_nitro.clone());
        let mono = cx.theme().mono_font_family.clone();
        let actor = self.actor(cx);
        let sel = self.sel_ctx(id, cx);
        let hovered = self.hovered == Some(id);
        let highlighted = self.highlight.is_some_and(|(h, _)| h == id);
        let revealed = self.revealed.get(&id).cloned().unwrap_or_default();
        let attach_revealed = self.revealed_attachments.contains(&id);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let mc = MediaCtx {
            scale: window.scale_factor(),
            autoplay: autoplay_setting && session.window_active,
            hovered,
            demo: images.offline,
            available: self.media.borrow().available(),
        };
        let animate = mc.gifs_play();
        let Some(m) = find(&s, ch, id) else { return div().into_any_element() };
        let guild = s.channels.get(&ch).and_then(|c| c.guild_id);
        let me = s.me.id;
        let own = m.author.id == me;
        let manage = guild.is_some() && s.permissions(me, ch) & perms::MANAGE_MESSAGES != 0 || guild.is_none() && own;
        let local = m.local.pending || m.local.failed;
        let caps = Caps { own, manage: manage || own && guild.is_none(), pinned: m.pinned, local: m.local.failed, text: !m.content.is_empty(), logged: m.local.deleted_at.is_some() || !m.local.edits.is_empty(), deleted: m.local.deleted_at.is_some() };
        let mentions_me = m.mentions_user(me) || guild.is_some_and(|g| s.members.get(&g).and_then(|mm| mm.get(&me)).is_some_and(|mem| m.mention_roles.iter().any(|r| mem.roles.contains(r))));
        let deleted = m.local.deleted_at;

        let on_md = {
            let actor = actor.clone();
            let id = id;
            Rc::new(move |a: md::MdAction, window: &mut Window, cx: &mut App| actor(MsgAction::Md(id, a), window, cx)) as md::ActionFn
        };
        macro_rules! mk_ctx {
            ($color:expr, $revealed:expr) => {
                MdCtx {
            store: &s,
            guild,
            pal: p,
            images,
            h24,
            font_size: font,
            mono: mono.clone(),
            revealed: $revealed,
            on_action: on_md.clone(),
            counter: Cell::new(0),
            spoiler_counter: Cell::new(0),
            color: $color,
            scale: 1.0,
            animate,
            sel: sel.clone(),
                }
            };
        }

        // ---- system messages ----
        if m.is_system() {
            let name = s.display_name(guild, m.author.id);
            let (icon, text, color) = match m.kind {
                7 => (icons::ARROW_DOWN, format!("{name} joined the server."), p.success),
                8..=11 => (icons::GIFT, format!("{name} just boosted the server!"), p.accent),
                6 => (icons::PIN, format!("{name} pinned a message to this channel."), p.text_muted),
                18 => (icons::MESSAGES, format!("{name} started a thread: {}", m.content), p.text_muted),
                1 => (icons::USER_PLUS, format!("{name} added someone to the group."), p.success),
                2 => (icons::LOG_OUT, format!("{name} left the group."), p.danger),
                3 => (icons::PHONE, format!("{name} started a call."), p.success),
                4 => (icons::PENCIL, format!("{name} changed the channel name: {}", m.content), p.text_muted),
                _ => (icons::INFO, if m.content.is_empty() { format!("{name}: system message") } else { m.content.clone() }, p.text_muted),
            };
            let time: SharedString = crate::fmt::message_time(m.created_ms() as i64, h24).into();
            let thread = m.thread.as_ref().map(|t| t.id).or(if m.kind == 18 { m.message_reference.as_ref().and_then(|r| r.channel_id) } else { None });
            let w = self.session.downgrade();
            return div().w_full().pt(px(8.)).child(div()
                .id(("msg", id.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .px(px(GUTTER))
                .py(px(4.))
                .hover(|s| s.bg(p.hover.opacity(0.4)))
                .child(div().w(px(40.)).flex().justify_center().child(icons::icon(icon, 16., color)))
                .child(div().text_color(p.text_muted).text_size(px(font - 1.)).child(SharedString::from(text)))
                .child(div().text_size(px(11.)).text_color(p.text_faint).child(time))
                .when_some(thread, |d, t| {
                    d.child(div().id("open-thread").text_size(px(13.)).text_color(p.link).cursor_pointer().child("Open thread").on_click(move |_, _, cx| {
                        if let Some(s) = w.upgrade() {
                            s.update(cx, |s, cx| s.select_channel(t, cx));
                        }
                    }))
                }))
                .into_any_element();
        }

        // ---- reply preview ----
        let reply = (m.kind == 19 || m.message_reference.as_ref().is_some_and(|r| r.kind == 0 && m.message_snapshots.is_empty()))
            .then(|| self.reply_preview(&s, images, &p, guild, m, font, cx))
            .flatten();

        // ---- header ----
        let name = s.display_name(guild, m.author.id);
        let name_color = guild.and_then(|g| s.member_color(g, m.author.id)).map(rgb_u32).unwrap_or(p.header);
        let time = crate::fmt::message_time(m.created_ms() as i64, h24);
        let full = crate::fmt::full_time(m.created_ms() as i64, h24);
        let bot_tag = if m.webhook_id.is_some() { Some("APP") } else if m.author.bot { Some("BOT") } else { None };

        // ---- body ----
        let parsed = session.md.message_nitro(m, &s, &nitro, session.backend.demo_ast.borrow().get(&m.id));
        let body_color = if m.local.failed {
            Some(p.danger)
        } else if deleted.is_some() {
            Some(p.deleted_fg)
        } else {
            None
        };
        let mut body = div().flex().flex_col().min_w_0().text_size(px(font)).line_height(px(font * 1.375));
        if !m.local.edits.is_empty() {
            for (i, (old, at)) in m.local.edits.iter().enumerate() {
                let pv = session.md.text(old);
                let empty = HashSet::new();
                let ctx = mk_ctx!(Some(p.edit_history), &empty);
                let at_s: SharedString = format!("edited {}", crate::fmt::full_time(*at, h24)).into();
                body = body.child(
                    div()
                        .id(("edit", i))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_end()
                        .gap(px(4.))
                        .opacity(0.75)
                        .child(md::render(&pv.blocks, &ctx, false))
                        .child(div().text_size(px(10.)).text_color(p.text_faint).child("(earlier version)"))
                        .tooltip(tooltip(at_s)),
                );
            }
        }
        if !m.content.is_empty() && !only_media_link(m) {
            let ctx = mk_ctx!(body_color, &revealed);
            let edited = m.edited_timestamp.as_ref().map(|t| crate::fmt::parse_iso(t).map(|ms| crate::fmt::full_time(ms, h24)).unwrap_or_default());
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(4.))
                    .child(div().min_w_0().max_w_full().child(md::render(&parsed.blocks, &ctx, parsed.jumbo)))
                    .when_some(edited, |d, e| d.child(div().id("edited").text_size(px(10.)).text_color(p.text_faint).child("(edited)").tooltip(tooltip(e)))),
            );
        }
        if let Some(at) = deleted {
            let when: SharedString = format!("Deleted {}", crate::fmt::full_time(at, h24)).into();
            body = body.child(
                div()
                    .id("deleted-mark")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(11.))
                    .text_color(p.danger)
                    .child(icons::icon(icons::TRASH, 12., p.danger))
                    .child("deleted")
                    .tooltip(tooltip(when)),
            );
        }
        // Forwards.
        for snap in &m.message_snapshots {
            let sp = session.md.text(&snap.message.content);
            let empty = HashSet::new();
            let ctx = mk_ctx!(None, &empty);
            let mut fwd = div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .mt(px(4.))
                .pl(px(12.))
                .border_l_4()
                .border_color(p.divider)
                .child(div().flex().flex_row().items_center().gap(px(4.)).text_size(px(12.)).text_color(p.text_faint).child(icons::icon(icons::FORWARD, 12., p.text_faint)).child("Forwarded"))
                .child(md::render(&sp.blocks, &ctx, false));
            for a in &snap.message.attachments {
                fwd = fwd.child(self.attachment(&mc, images, &p, id, a, true, cx));
            }
            for e in &snap.message.embeds {
                fwd = fwd.child(self.embed(&mc, images, &p, id, e, &mk_ctx!(None, &HashSet::new()), cx));
            }
            // Where it came from: "#channel - time >", jumps to the original
            // when we can see that channel.
            if let Some(r) = m.message_reference.as_ref().filter(|r| r.kind == 1)
                && let Some(oc) = r.channel_id
            {
                let when = snap.message.timestamp.as_deref().and_then(crate::fmt::parse_iso).map(|ms| crate::fmt::message_time(ms, h24)).unwrap_or_default();
                let visible = s.channels.contains_key(&oc);
                let place = if visible {
                    let ch = s.channels.get(&oc);
                    let private = ch.is_some_and(|c| c.kind.is_private());
                    let name = s.channel_name(oc);
                    let guild = r.guild_id.or(ch.and_then(|c| c.guild_id)).and_then(|g| s.guilds.get(&g)).map(|g| g.name.clone());
                    match (private, guild) {
                        (true, _) => name,
                        (false, Some(g)) if Some(oc) != self.channel => format!("#{name} ({g})"),
                        _ => format!("#{name}"),
                    }
                } else {
                    r.guild_id.and_then(|g| s.guilds.get(&g)).map(|g| g.name.clone()).unwrap_or_else(|| "a channel you can't see".into())
                };
                let label = SharedString::from(if when.is_empty() { place } else { format!("{place} \u{2022} {when}") });
                let mut foot = div()
                    .id(("fwd-src", id.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(12.))
                    .text_color(p.text_faint)
                    .child(label);
                if visible && let Some(om) = r.message_id {
                    foot = foot
                        .cursor_pointer()
                        .hover(|d| d.text_color(p.text).underline())
                        .child(icons::icon(icons::CHEVRON_RIGHT, 12., p.text_faint))
                        .tooltip(tooltip("Go to original message"))
                        .on_click(self.on(MsgAction::JumpTo(oc, om), cx));
                }
                fwd = fwd.child(foot);
            }
            body = body.child(fwd);
        }
        for a in m.attachments.iter().filter(|a| !parsed.hide_attachments.contains(&a.id)) {
            body = body.child(self.attachment(&mc, images, &p, id, a, attach_revealed, cx));
        }
        for e in m.embeds.iter().filter(|e| !e.url.as_ref().is_some_and(|u| parsed.hide_embed_urls.contains(u))) {
            // Image-only link previews of a bare link replace the link like Discord.
            body = body.child(self.embed(&mc, images, &p, id, e, &mk_ctx!(None, &HashSet::new()), cx));
        }
        for st in m.sticker_items.iter().chain(parsed.stickers.iter().filter(|x| !m.sticker_items.iter().any(|y| y.id == x.id))) {
            body = body.child(sticker(images, &p, st, animate));
        }
        if let Some(t) = &m.thread {
            let tid = t.id;
            let tname: SharedString = t.name.clone().unwrap_or_default().into();
            let count: SharedString = format!("{} messages", t.message_count.unwrap_or(0)).into();
            let w = self.session.downgrade();
            body = body.child(
                div()
                    .id("thread-card")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .mt(px(4.))
                    .p(px(8.))
                    .max_w(px(480.))
                    .rounded(px(6.))
                    .bg(p.embed_bg)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .child(icons::icon(icons::MESSAGES, 18., p.text_muted))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(tname))
                    .child(div().text_size(px(12.)).text_color(p.link).child(count))
                    .on_click(move |_, _, cx| {
                        if let Some(s) = w.upgrade() {
                            s.update(cx, |s, cx| s.select_channel(tid, cx));
                        }
                    }),
            );
        }
        if !m.reactions.is_empty() {
            body = body.child(self.reactions(images, &p, id, m, animate, cx));
        }
        if m.local.failed {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .text_color(p.danger)
                    .child("Message failed to send.")
                    .child(div().id("retry").text_color(p.link).cursor_pointer().child("Retry").on_click(self.on(MsgAction::Retry(id), cx)))
                    .child(div().id("discard").text_color(p.link).cursor_pointer().child("Discard").on_click(self.on(MsgAction::Discard(id), cx))),
            );
        }

        // ---- assemble ----
        let avatar_el = (!cont).then(|| avatar(images, &p, &m.author, 40., None, p.chat, anim_hover && hovered));
        let author_id = m.author.id;
        let content_col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .when(!cont, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("author")
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(font))
                                .text_color(name_color)
                                .cursor_pointer()
                                .hover(|s| s.underline())
                                .child(SharedString::from(name.clone()))
                                .on_click({
                                    let actor = actor.clone();
                                    move |_, window, cx| actor(MsgAction::Md(id, md::MdAction::User(author_id)), window, cx)
                                }),
                        )
                        .when_some(bot_tag, |d, t| {
                            d.child(div().px(px(4.)).rounded(px(3.)).bg(p.accent).text_color(p.accent_fg).text_size(px(10.)).font_weight(FontWeight::BOLD).child(t))
                        })
                        .child(div().id("time").text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(time)).tooltip(tooltip(full.clone())))
                        .when(m.local.pending, |d| d.child(div().text_size(px(11.)).text_color(p.text_faint).child("sending…"))),
                )
            })
            .child(body);
        let gutter = if cont {
            div()
                .w(px(40.))
                .flex_none()
                .flex()
                .justify_end()
                .pt(px(3.))
                .child(div().invisible().group_hover("msg", |s| s.visible()).text_size(px(10.)).text_color(p.text_faint).child(SharedString::from(crate::fmt::short_time(m.created_ms() as i64, h24))))
                .into_any_element()
        } else {
            div()
                .id("avatar")
                .flex_none()
                .pt(px(2.))
                .cursor_pointer()
                .children(avatar_el)
                .on_click({
                    let actor = actor.clone();
                    move |_, window, cx| actor(MsgAction::Md(id, md::MdAction::User(author_id)), window, cx)
                })
                .into_any_element()
        };
        let bg = if highlighted {
            Some(p.highlight_row_bg)
        } else if deleted.is_some() {
            Some(p.deleted_bg)
        } else if mentions_me {
            Some(p.mention_row_bg)
        } else {
            None
        };
        let toolbar = self.toolbar(id, caps, hovered && self.shift, &p, cx);
        let menu_actor = actor.clone();
        let media_urls = Rc::new(ChatView::media_urls(m, images));
        drop(s);
        // List rows are measured without margins: spacing goes in padding.
        let top = if cont || compact { 0. } else { 16. };
        let row = div()
            .id(("msg", id.0))
            .group("msg")
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .pl(px(GUTTER))
            .pr(px(GUTTER))
            .py(px(if compact { 1. } else { 2. }))
            .when_some(bg, |d, bg| d.bg(bg))
            .when(bg.is_none(), |d| d.hover(|s| s.bg(p.hover.opacity(0.35))))
            .when(mentions_me && !highlighted, |d| d.child(div().absolute().left_0().top_0().bottom_0().w(px(2.)).bg(p.mention_row_bar)))
            .when(local && !m_failed(caps), |d| d.opacity(0.55))
            .children(reply)
            .child(div().flex().flex_row().gap(px(16.)).child(gutter).child(content_col))
            .child(toolbar)
            .on_hover(cx.listener(move |this, h: &bool, window, cx| {
                this.shift = window.modifiers().shift;
                let new = if *h { Some(id) } else { this.hovered.filter(|x| *x != id) };
                if new != this.hovered {
                    let old = this.hovered;
                    this.hovered = new;
                    if anim_hover {
                        for x in [old, new].into_iter().flatten() {
                            if let Some(ix) = this.index.get(&x) {
                                this.list.splice(*ix..*ix + 1, 1);
                            }
                        }
                    }
                    // Avatars, GIFs (play on hover with autoplay off) and the
                    // Shift toolbar depend on it.
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| this.set_shift(ev.modifiers.shift, cx)))
            .context_menu({
                let chat = cx.entity().downgrade();
                move |menu, _, cx| {
                    // A text selection: "Copy" first, its text taken now (the
                    // click on the menu clears the selection).
                    let text = chat.upgrade().map(|c| c.read(cx).selected_text(cx)).filter(|t| !t.is_empty());
                    let menu = match text {
                        Some(t) => menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(t.clone())))).separator(),
                        None => menu,
                    };
                    menu_items(menu, id, caps, &media_urls, menu_actor.clone())
                }
            });
        div().w_full().pt(px(top)).child(row).into_any_element()
    }

    /// Hover toolbar. `expanded` (Shift held over this message): every quick
    /// action inline, like Discord; Delete then skips the confirmation.
    fn toolbar(&self, id: Id, caps: Caps, expanded: bool, p: &Pal, cx: &Context<Self>) -> AnyElement {
        let p = *p;
        let more_actor = self.actor(cx);
        let mut bar = div()
            .id("toolbar")
            .absolute()
            .top(px(-16.))
            .right(px(GUTTER))
            .flex()
            .flex_row()
            .items_center()
            .p(px(2.))
            .rounded(px(6.))
            .border_1()
            .border_color(p.border)
            .bg(p.elevated)
            .shadow_md()
            .invisible()
            .group_hover("msg", |s| s.visible());
        if !caps.local {
            for (eid, e) in [("q1", "👍"), ("q2", "😂"), ("q3", "❤️")] {
                let e = Emoji { name: Some(e.to_owned()), ..Default::default() };
                bar = bar.child(
                    div()
                        .id(eid)
                        .size(px(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .child(e.name.clone().unwrap_or_default())
                        .on_click(self.on(MsgAction::React(id, e), cx)),
                );
            }
            bar = bar
                .child(icon_button("tb-react", icons::SMILE, 18., p.text_muted, p.hover, "Add Reaction", self.on(MsgAction::PickReaction(id), cx)))
                .child(icon_button("tb-reply", icons::REPLY, 18., p.text_muted, p.hover, "Reply", self.on(MsgAction::Reply(id), cx)))
                .child(icon_button("tb-forward", icons::FORWARD, 18., p.text_muted, p.hover, "Forward", self.on(MsgAction::Forward(id), cx)));
            if caps.own && caps.text {
                bar = bar.child(icon_button("tb-edit", icons::PENCIL, 18., p.text_muted, p.hover, "Edit", self.on(MsgAction::Edit(id), cx)));
            }
        }
        if expanded {
            if !caps.local {
                if caps.manage {
                    bar = bar.child(icon_button("tb-pin", icons::PIN, 18., p.text_muted, p.hover, if caps.pinned { "Unpin Message" } else { "Pin Message" }, self.on(MsgAction::Pin(id, !caps.pinned), cx)));
                }
                if caps.text {
                    bar = bar.child(icon_button("tb-copy-text", icons::CLIPBOARD, 18., p.text_muted, p.hover, "Copy Text", self.on(MsgAction::CopyText(id), cx)));
                }
                bar = bar
                    .child(icon_button("tb-copy-link", icons::LINK, 18., p.text_muted, p.hover, "Copy Message Link", self.on(MsgAction::CopyLink(id), cx)))
                    .child(icon_button("tb-copy-id", icons::COPY, 18., p.text_muted, p.hover, "Copy Message ID", self.on(MsgAction::CopyId(id), cx)));
                if caps.own || caps.manage {
                    bar = bar.child(icon_button("tb-delete", icons::TRASH, 18., p.danger, p.hover, "Delete Message (no confirmation while Shift is held)", self.on(MsgAction::Delete(id), cx)));
                }
            } else {
                bar = bar
                    .child(icon_button("tb-retry", icons::ROTATE, 18., p.text_muted, p.hover, "Retry", self.on(MsgAction::Retry(id), cx)))
                    .child(icon_button("tb-discard", icons::TRASH, 18., p.danger, p.hover, "Discard", self.on(MsgAction::Discard(id), cx)));
            }
        }
        bar.child(
            Button::new("tb-more")
                .ghost()
                .compact()
                .icon(gpui_component::Icon::empty().path(icons::ELLIPSIS))
                .dropdown_menu(move |menu, _, _| menu_items(menu, id, caps, &[], more_actor.clone())),
        )
        .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn reply_preview(&self, s: &Store, images: &Images, p: &Pal, guild: Option<Id>, m: &Message, font: f32, cx: &Context<Self>) -> Option<AnyElement> {
        let r = m.message_reference.as_ref()?;
        let target = r.message_id?;
        let rch = r.channel_id.unwrap_or(m.channel_id);
        let refd: Option<Message> = m.referenced_message.as_deref().cloned().or_else(|| find(s, rch, target).cloned());
        let line = div().w(px(34.)).h(px(10.)).ml(px(18.)).mt(px(8.)).border_l_2().border_t_2().border_color(p.text_faint.opacity(0.6)).rounded_tl(px(6.));
        let inner = match refd {
            Some(rm) => {
                let name = s.display_name(guild, rm.author.id);
                let color = guild.and_then(|g| s.member_color(g, rm.author.id)).map(rgb_u32).unwrap_or(p.header);
                let ping = m.mentions.iter().any(|u| u.id == rm.author.id);
                let text = {
                    let parsed = self.session.read(cx).md.text(&rm.content);
                    let t = md::plain(&parsed.blocks, s, guild);
                    if t.is_empty() {
                        if !rm.attachments.is_empty() { "Click to see attachment".to_owned() } else { "Click to see message".to_owned() }
                    } else {
                        t.replace('\n', " ")
                    }
                };
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .min_w_0()
                    .text_size(px(font - 1.5))
                    .child(avatar(images, p, &rm.author, 16., None, p.chat, false))
                    .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_color(color).child(SharedString::from(if ping { format!("@{name}") } else { name })))
                    .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_color(p.text_muted).child(SharedString::from(text.chars().take(200).collect::<String>())))
            }
            None => div().text_size(px(font - 1.5)).italic().text_color(p.text_faint).child("Original message was deleted"),
        };
        Some(
            div()
                .id("reply")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .min_w_0()
                .cursor_pointer()
                .child(line)
                .child(inner)
                .on_click(self.on(MsgAction::JumpTo(rch, target), cx))
                .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn attachment(&self, mc: &MediaCtx, images: &Images, p: &Pal, msg: Id, a: &Attachment, revealed: bool, cx: &Context<Self>) -> AnyElement {
        let p = *p;
        let spoiler = a.is_spoiler() && !revealed;
        if a.is_audio() && !spoiler {
            return if is_voice_message(a) { self.voice_message(mc, &p, msg, a, cx) } else { self.audio_card(mc, &p, msg, a, cx) };
        }
        if a.is_image() || a.is_video() {
            let (w, h) = match (a.width, a.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
                _ if a.is_video() => (1280, 720),
                _ => (400, 300),
            };
            let (dw, dh) = fit(w, h, MAX_W, MAX_H);
            let src = if a.proxy_url.is_empty() { a.url.clone() } else { a.proxy_url.clone() };
            let thumb = if a.is_video() { format!("{}{}format=webp", src, if src.contains('?') { "&" } else { "?" }) } else { src.clone() };
            let url = sized(&thumb, (dw * 2.) as u32, (dh * 2.) as u32);
            let loaded = images.get(&url);
            let failed = images.failed(&url);
            if a.is_video() && !spoiler {
                let poster = loaded.map(|l| l.image);
                let vurl = if a.url.is_empty() { a.proxy_url.clone() } else { a.url.clone() };
                let spec = source(&vurl, Kind::Video, mc, a.id.0, w, h, 12.).map(|src| Spec { key: MediaKey::new(msg, &vurl), kind: Kind::Video, src, size: (mc.px_of(dw), mc.px_of(dh)) });
                let tip: SharedString = format!("Open {} in mpv", a.filename).into();
                return self.video_box(mc, &p, spec, poster, dw, dh, (w, h), (MsgAction::Media(vurl), tip), cx);
            }
            let mut frame = div().id(("att", a.id.0)).relative().w(px(dw)).h(px(dh)).mt(px(4.)).rounded(px(8.)).overflow_hidden().bg(p.embed_bg).cursor_pointer();
            frame = match loaded {
                Some(l) if !spoiler => frame.child(img(images.frame(&l, mc.gifs_play())).size_full().object_fit(ObjectFit::Cover)),
                Some(l) => frame.child(img(l.image).size_full().object_fit(ObjectFit::Cover).opacity(0.15)),
                None if failed => frame.child(div().size_full().flex().items_center().justify_center().child(icons::icon(icons::IMAGE, 32., p.text_faint))),
                None => frame,
            };
            if spoiler {
                return frame
                    .child(div().absolute().inset_0().flex().items_center().justify_center().bg(p.spoiler.opacity(0.85)).child(div().px(px(10.)).py(px(4.)).rounded_full().bg(gpui::black().opacity(0.6)).text_color(gpui::white()).font_weight(FontWeight::BOLD).text_size(px(13.)).child("SPOILER")))
                    .on_click(self.on(MsgAction::RevealAttachment(msg), cx))
                    .into_any_element();
            }
            let big = sized(&src, w.min(2048), h.min(2048));
            return frame
                .when(a.filename.to_lowercase().ends_with(".gif"), |d| d.child(div().absolute().top(px(6.)).left(px(6.)).px(px(4.)).rounded(px(3.)).bg(gpui::black().opacity(0.6)).text_color(gpui::white()).text_size(px(10.)).font_weight(FontWeight::BOLD).child("GIF")))
                .on_click(self.on(MsgAction::Image { url: big, original: a.url.clone(), width: w, height: h }, cx))
                .into_any_element();
        }
        let icon = if a.filename.ends_with(".txt") || a.filename.ends_with(".md") || a.filename.ends_with(".log") { icons::FILE_TEXT } else { icons::FILE };
        let name: SharedString = a.filename.clone().into();
        let size: SharedString = match a.duration_secs {
            Some(d) => format!("{} · {}", crate::fmt::duration(d), crate::fmt::human_size(a.size)).into(),
            None => crate::fmt::human_size(a.size).into(),
        };
        div()
            .id(("att", a.id.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .mt(px(4.))
            .p(px(12.))
            .w(px(420.))
            .max_w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.embed_bg)
            .child(icons::icon(icon, 30., p.accent))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().id("fname").overflow_hidden().whitespace_nowrap().text_ellipsis().text_color(p.link).cursor_pointer().hover(|s| s.underline()).child(name).on_click(self.on(MsgAction::Download { url: a.url.clone(), filename: a.filename.clone() }, cx)))
                    .child(div().text_size(px(12.)).text_color(p.text_faint).child(size)),
            )
            .child(icon_button("dl", icons::DOWNLOAD, 20., p.text_muted, p.hover, "Download to ~/Downloads", self.on(MsgAction::Download { url: a.url.clone(), filename: a.filename.clone() }, cx)))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn embed(&self, mc: &MediaCtx, images: &Images, p: &Pal, msg: Id, e: &Embed, ctx: &MdCtx, cx: &Context<Self>) -> AnyElement {
        let p = *p;
        let kind = e.kind.as_deref().unwrap_or("rich");
        let media_url = |m: &corvid_discord::model::EmbedMedia| m.proxy_url.clone().filter(|u| !u.is_empty()).unwrap_or_else(|| m.url.clone());
        // The embed's video through Discord's media proxy (never the
        // third-party URL itself).
        let proxied_video = e.video.as_ref().and_then(|v| v.proxy_url.clone()).filter(|u| crate::images::allowed(u));
        // Picker GIFs (Tenor/Giphy/Klipy) are MP4 "gifv": play them inline.
        if kind == "gifv" {
            let m = e.thumbnail.as_ref().or(e.image.as_ref());
            let v = e.video.as_ref();
            let (w, h) = (v.and_then(|v| v.width).or(m.and_then(|m| m.width)).unwrap_or(400), v.and_then(|v| v.height).or(m.and_then(|m| m.height)).unwrap_or(300));
            let (dw, dh) = fit(w, h, MAX_W, MAX_H);
            let poster_src = m.map(media_url);
            let poster = poster_src.as_ref().and_then(|s| images.get(&sized(s, (dw * 2.) as u32, (dh * 2.) as u32))).map(|l| images.frame(&l, mc.gifs_play()));
            let spec = proxied_video.as_ref().and_then(|u| {
                source(u, Kind::Gifv, mc, msg.0 ^ hash_str(u), mc.px_of(dw), mc.px_of(dh), 4.).map(|src| Spec { key: MediaKey::new(msg, u), kind: Kind::Gifv, src, size: (mc.px_of(dw), mc.px_of(dh)) })
            });
            let fallback = match (&proxied_video, &poster_src, m) {
                (Some(u), _, _) => MsgAction::Media(u.clone()),
                (None, Some(s), Some(m)) => MsgAction::Image { url: sized(s, w.min(2048), h.min(2048)), original: m.url.clone(), width: w, height: h },
                _ => MsgAction::Md(msg, md::MdAction::OpenUrl { url: e.url.clone().unwrap_or_default(), masked: false }),
            };
            return self.gifv_box(mc, &p, spec, poster, dw, dh, (w, h), fallback, cx);
        }
        // Bare media embeds: just the picture.
        if kind == "image" {
            let Some(m) = e.thumbnail.as_ref().or(e.image.as_ref()) else { return div().into_any_element() };
            let (w, h) = (m.width.unwrap_or(400), m.height.unwrap_or(300));
            let (dw, dh) = fit(w, h, MAX_W, MAX_H);
            let src = media_url(m);
            let url = sized(&src, (dw * 2.) as u32, (dh * 2.) as u32);
            let loaded = images.get(&url).map(|l| images.frame(&l, mc.gifs_play()));
            let gifv = false;
            let big = sized(&src, w.min(2048), h.min(2048));
            let action = MsgAction::Image { url: big, original: m.url.clone(), width: w, height: h };
            return div()
                .id(("embed-media", msg.0 ^ hash_str(&src)))
                .relative()
                .w(px(dw))
                .h(px(dh))
                .mt(px(4.))
                .rounded(px(8.))
                .overflow_hidden()
                .bg(p.embed_bg)
                .cursor_pointer()
                .when_some(loaded, |d, f| d.child(img(f).size_full().object_fit(ObjectFit::Cover)))
                .when(gifv, |d| d.child(div().absolute().top(px(6.)).left(px(6.)).px(px(4.)).rounded(px(3.)).bg(gpui::black().opacity(0.6)).text_color(gpui::white()).text_size(px(10.)).font_weight(FontWeight::BOLD).child("GIF")))
                .on_click(self.on(action, cx))
                .into_any_element();
        }
        // A bare video link (embed with only the video, e.g. a posted .mp4):
        // the inline player alone.
        if kind == "video" && e.title.is_none() && e.description.is_none() && proxied_video.is_some() {
            let u = proxied_video.clone().unwrap_or_default();
            let v = e.video.as_ref();
            let (w, h) = (v.and_then(|v| v.width).unwrap_or(1280), v.and_then(|v| v.height).unwrap_or(720));
            let (dw, dh) = fit(w, h, MAX_W, MAX_H);
            let poster = e.thumbnail.as_ref().and_then(|m| images.get(&sized(&media_url(m), (dw * 2.) as u32, (dh * 2.) as u32))).map(|l| l.image);
            let spec = source(&u, Kind::Video, mc, msg.0 ^ hash_str(&u), w, h, 12.).map(|src| Spec { key: MediaKey::new(msg, &u), kind: Kind::Video, src, size: (mc.px_of(dw), mc.px_of(dh)) });
            return self.video_box(mc, &p, spec, poster, dw, dh, (w, h), (MsgAction::Media(u), "Open in mpv".into()), cx);
        }
        let bar = e.color.map(rgb_u32).unwrap_or(p.border);
        let mut col = div().flex().flex_col().gap(px(6.)).flex_1().min_w_0();
        if let Some(pr) = e.provider.as_ref().and_then(|x| x.name.clone()) {
            col = col.child(div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(pr)));
        }
        if let Some(a) = &e.author {
            let icon = a.proxy_icon_url.clone().or(a.icon_url.clone()).and_then(|u| images.get(&sized(&u, 48, 48)));
            let url = a.url.clone();
            col = col.child(
                div()
                    .id("embed-author")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .when_some(icon, |d, l| d.child(img(l.image).size(px(24.)).rounded_full()))
                    .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(a.name.clone())))
                    .when_some(url, |d, u| d.cursor_pointer().on_click(self.on(MsgAction::Md(msg, md::MdAction::OpenUrl { url: u, masked: false }), cx))),
            );
        }
        if let Some(t) = &e.title {
            let url = e.url.clone();
            col = col.child(
                div()
                    .id("embed-title")
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if url.is_some() { p.link } else { p.header })
                    .child(SharedString::from(t.clone()))
                    .when_some(url, |d, u| d.cursor_pointer().hover(|s| s.underline()).on_click(self.on(MsgAction::Md(msg, md::MdAction::OpenUrl { url: u, masked: false }), cx))),
            );
        }
        if let Some(d) = &e.description {
            let parsed = self.session.read(cx).md.text(d);
            col = col.child(div().text_size(px(14.)).child(md::render(&parsed.blocks, ctx, false)));
        }
        if !e.fields.is_empty() {
            let mut grid = div().flex().flex_row().flex_wrap().gap(px(8.));
            for f in &e.fields {
                let parsed = self.session.read(cx).md.text(&f.value);
                grid = grid.child(
                    div()
                        .flex()
                        .flex_col()
                        .when(f.inline, |d| d.w(px(150.)))
                        .when(!f.inline, |d| d.w_full())
                        .child(div().text_size(px(13.)).font_weight(FontWeight::BOLD).child(SharedString::from(f.name.clone())))
                        .child(div().text_size(px(14.)).child(md::render(&parsed.blocks, ctx, false))),
                );
            }
            col = col.child(grid);
        }
        // Twitter/X and similar send their video (via Discord's proxy) on
        // "rich"/"article" embeds; YouTube & co. have none: their page is
        // resolved natively when played.
        let external = if proxied_video.is_none() && crate::media::ext::available() {
            e.video.as_ref().map(|v| v.url.clone()).into_iter().chain(e.url.clone()).find(|u| crate::media::ext::page(u).is_some())
        } else {
            None
        };
        let is_video = e.video.is_some() && (kind == "video" || proxied_video.is_some()) || external.is_some();
        // Large image (or a video's thumbnail with a play button).
        let big_media = e.image.as_ref().or(if is_video { e.thumbnail.as_ref() } else { None });
        if let Some(m) = big_media {
            let (w, h) = (m.width.unwrap_or(400), m.height.unwrap_or(225));
            let (dw, dh) = fit(w, h, 400., 300.);
            let src = media_url(m);
            let url = sized(&src, (dw * 2.) as u32, (dh * 2.) as u32);
            let loaded = images.get(&url);
            if is_video && let Some(u) = proxied_video.clone() {
                // Video through Discord's proxy: inline player.
                let poster = loaded.map(|l| l.image);
                let spec = source(&u, Kind::Video, mc, msg.0 ^ hash_str(&u), w, h, 12.).map(|src| Spec { key: MediaKey::new(msg, &u), kind: Kind::Video, src, size: (mc.px_of(dw), mc.px_of(dh)) });
                let ext = e.url.clone().unwrap_or_else(|| u.clone());
                col = col.child(self.video_box(mc, &p, spec, poster, dw, dh, (w, h), (MsgAction::Md(msg, md::MdAction::OpenUrl { url: ext, masked: false }), "Open externally".into()), cx));
            } else if is_video && let Some(u) = external.clone() {
                // YouTube / Twitch clip / Streamable / Vimeo: native player.
                let poster = loaded.map(|l| l.image);
                let (vw, vh) = e.video.as_ref().map(|v| (v.width.unwrap_or(w), v.height.unwrap_or(h))).unwrap_or((w, h));
                let src = if mc.demo { Some(crate::media::Source::demo(Kind::Video, msg.0 ^ hash_str(&u), vw, vh, 12.)) } else { crate::media::Source::external(&u) };
                let spec = src.map(|src| Spec { key: MediaKey::new(msg, &u), kind: Kind::Video, src, size: (mc.px_of(dw), mc.px_of(dh)) });
                let open = e.url.clone().unwrap_or_else(|| u.clone());
                col = col.child(self.video_box(mc, &p, spec, poster, dw, dh, (vw, vh), (MsgAction::Md(msg, md::MdAction::OpenUrl { url: open, masked: false }), "Open in browser".into()), cx));
            } else {
            let loaded = loaded.map(|l| images.frame(&l, mc.gifs_play()));
            let action = if is_video {
                MsgAction::Md(msg, md::MdAction::OpenUrl { url: e.url.clone().unwrap_or_default(), masked: false })
            } else {
                MsgAction::Image { url: sized(&src, w.min(2048), h.min(2048)), original: m.url.clone(), width: w, height: h }
            };
            col = col.child(
                div()
                    .id("embed-image")
                    .relative()
                    .w(px(dw))
                    .h(px(dh))
                    .rounded(px(6.))
                    .overflow_hidden()
                    .bg(p.chat)
                    .cursor_pointer()
                    .when_some(loaded, |d, f| d.child(img(f).size_full().object_fit(ObjectFit::Cover)))
                    .when(is_video, |d| {
                        d.child(div().absolute().inset_0().flex().items_center().justify_center().child(div().size(px(56.)).rounded_full().bg(gpui::black().opacity(0.65)).flex().items_center().justify_center().child(icons::icon(icons::PLAY, 28., gpui::white()))))
                            .child(div().absolute().bottom(px(6.)).right(px(6.)).flex().flex_row().items_center().gap(px(4.)).px(px(6.)).py(px(2.)).rounded(px(4.)).bg(gpui::black().opacity(0.65)).text_color(gpui::white()).text_size(px(11.)).child(icons::icon(icons::EXTERNAL, 11., gpui::white())).child("Open externally"))
                            .tooltip(tooltip("Open in browser"))
                    })
                    .on_click(self.on(action, cx)),
            );
            }
        }
        if let Some(f) = &e.footer {
            let icon = f.proxy_icon_url.clone().or(f.icon_url.clone()).and_then(|u| images.get(&sized(&u, 40, 40)));
            let ts = e.timestamp.as_ref().and_then(|t| crate::fmt::parse_iso(t)).map(|ms| format!(" • {}", crate::fmt::message_time(ms, ctx.h24))).unwrap_or_default();
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(p.text_faint)
                    .when_some(icon, |d, l| d.child(img(l.image).size(px(20.)).rounded_full()))
                    .child(SharedString::from(format!("{}{ts}", f.text))),
            );
        }
        let thumb = (!is_video).then(|| e.thumbnail.as_ref()).flatten().and_then(|m| {
            let src = media_url(m);
            let (dw, dh) = fit(m.width.unwrap_or(80), m.height.unwrap_or(80), 80., 80.);
            images.get(&sized(&src, (dw * 2.) as u32, (dh * 2.) as u32)).map(|l| (l, dw, dh, src, m.url.clone(), m.width.unwrap_or(80), m.height.unwrap_or(80)))
        });
        div()
            .flex()
            .flex_row()
            .mt(px(4.))
            .max_w(px(520.))
            .rounded(px(4.))
            .overflow_hidden()
            .bg(p.embed_bg)
            .child(div().w(px(4.)).flex_none().bg(bar))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(12.))
                    .flex_1()
                    .min_w_0()
                    .p(px(12.))
                    .child(col)
                    .when_some(thumb, |d, (l, dw, dh, src, orig, w, h)| {
                        d.child(
                            div()
                                .id("embed-thumb")
                                .flex_none()
                                .cursor_pointer()
                                .child(img(l.image).w(px(dw)).h(px(dh)).rounded(px(4.)))
                                .on_click(self.on(MsgAction::Image { url: sized(&src, w.min(2048), h.min(2048)), original: orig, width: w, height: h }, cx)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn reactions(&self, images: &Images, p: &Pal, id: Id, m: &Message, animate: bool, cx: &Context<Self>) -> AnyElement {
        let p = *p;
        let mut row = div().flex().flex_row().flex_wrap().gap(px(4.)).mt(px(4.));
        for (i, r) in m.reactions.iter().enumerate() {
            let emoji_el: AnyElement = match r.emoji.id {
                Some(_) => match r.emoji.url(48).and_then(|u| images.get(&u)) {
                    Some(l) => img(images.frame(&l, animate)).size(px(16.)).into_any_element(),
                    None => div().size(px(16.)).into_any_element(),
                },
                None => div().text_size(px(15.)).child(SharedString::from(r.emoji.name.clone().unwrap_or_default())).into_any_element(),
            };
            let who: SharedString = format!(":{}: · {} {}", r.emoji.name.clone().unwrap_or_default(), r.count, if r.me { "(including you)" } else { "" }).into();
            row = row.child(
                div()
                    .id(("reaction", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .h(px(24.))
                    .px(px(7.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if r.me { p.accent } else { gpui::transparent_black() })
                    .bg(if r.me { p.accent.opacity(0.15) } else { p.embed_bg })
                    .cursor_pointer()
                    .hover(|s| s.border_color(p.border))
                    .child(emoji_el)
                    .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(if r.me { p.accent } else { p.text_muted }).child(SharedString::from(r.count.to_string())))
                    .tooltip(tooltip(who))
                    .on_click(self.on(MsgAction::React(id, r.emoji.clone()), cx)),
            );
        }
        row.child(
            div()
                .id("add-reaction")
                .h(px(24.))
                .px(px(6.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .bg(p.embed_bg)
                .cursor_pointer()
                .invisible()
                .group_hover("msg", |s| s.visible())
                .child(icons::icon(icons::SMILE, 16., p.text_muted))
                .on_click(self.on(MsgAction::PickReaction(id), cx)),
        )
        .into_any_element()
    }
}

fn m_failed(c: Caps) -> bool {
    c.local
}

fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn sticker(images: &Images, p: &Pal, st: &StickerItem, animate: bool) -> AnyElement {
    let name: SharedString = st.name.clone().into();
    let url = sticker_url(st);
    let loaded = images.get(&url);
    if loaded.is_none() && st.format_type == 3 {
        // Lottie: rendered on the CPU by the loader; a labelled card until then.
        return div()
            .id(("sticker", st.id.0))
            .mt(px(4.))
            .size(px(160.))
            .rounded(px(8.))
            .bg(p.embed_bg)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .child(icons::icon(icons::STICKER, 40., p.text_faint))
            .child(div().text_size(px(12.)).text_color(p.text_muted).child(name.clone()))
            .tooltip(tooltip(name))
            .into_any_element();
    }
    div()
        .id(("sticker", st.id.0))
        .mt(px(4.))
        .size(px(160.))
        .when_some(loaded, |d, l| d.child(img(images.frame(&l, animate)).size_full().object_fit(ObjectFit::Contain)))
        .tooltip(tooltip(name))
        .into_any_element()
}


/// Discord hides a message's text when it is nothing but the link of its own
/// GIF / image embed (Tenor links, direct image URLs): the embed is the message.
fn only_media_link(m: &corvid_discord::model::Message) -> bool {
    let c = m.content.trim();
    if c.is_empty() || c.contains(char::is_whitespace) || !(c.starts_with("https://") || c.starts_with("http://")) {
        return false;
    }
    m.embeds.iter().any(|e| {
        matches!(e.kind.as_deref(), Some("gifv" | "image")) && e.url.as_deref().is_some_and(|u| u == c || u.trim_end_matches('/') == c.trim_end_matches('/'))
    })
}

#[cfg(test)]
mod only_link_tests {
    use super::only_media_link;
    use corvid_discord::model::{Embed, Message};

    fn m(content: &str, kind: &str, url: &str) -> Message {
        Message {
            content: content.into(),
            embeds: vec![Embed { kind: Some(kind.into()), url: Some(url.into()), ..Default::default() }],
            ..Default::default()
        }
    }

    #[test]
    fn hides_only_bare_media_links() {
        let t = "https://tenor.com/view/teto-plush-14951431768440204450";
        assert!(only_media_link(&m(t, "gifv", t)));
        assert!(only_media_link(&m("https://x.example/a.png", "image", "https://x.example/a.png")));
        assert!(!only_media_link(&m(&format!("look {t}"), "gifv", t)));
        assert!(!only_media_link(&m("https://youtu.be/x", "video", "https://youtu.be/x")));
        assert!(!only_media_link(&m(t, "gifv", "https://tenor.com/other")));
    }
}
