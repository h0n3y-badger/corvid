//! Channel sidebar: guild header, categories/channels/threads/voice members
//! (or Friends + DMs at home), the voice connection panel and the user panel.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::{active_threads, Changes, Session, UiRequest, VoiceStatus};
use crate::theme::{pal, Pal};
use crate::ui::widgets::{avatar, badge, channel_icon, icon_button, presence_dot, status_label, tooltip};
use corvid_discord::model::{ChannelKind, Id, Status};
use corvid_discord::Store;
use gpui::{div, img, prelude::*, px, AnyElement, Context, Entity, FontWeight, ObjectFit, ScrollHandle, SharedString, Window};
use gpui_component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_component::button::{Button, ButtonVariants};

pub struct Sidebar {
    session: Entity<Session>,
    scroll: ScrollHandle,
    _subs: Vec<gpui::Subscription>,
}

impl Sidebar {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let sub = cx.subscribe(&session, |_, _, ch: &Changes, cx| {
            if ch.sidebar() || !ch.messages.is_empty() || ch.relationships {
                cx.notify();
            }
        });
        let images = session.read(cx).images.clone();
        let sub2 = cx.observe(&images, |_, _, cx| cx.notify());
        Sidebar { session, scroll: ScrollHandle::new(), _subs: vec![sub, sub2] }
    }

    fn channel_row(&self, s: &Store, c: Id, depth: u8, cx: &Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let Some(ch) = s.channels.get(&c) else { return div().into_any_element() };
        let selected = session.nav.channel == Some(c) || ch.kind.is_voice() && session.voice.channel == Some(c);
        let muted = s.is_channel_muted(c);
        let unread = !muted && ch.kind.has_messages() && !ch.kind.is_voice() && s.is_unread(c);
        let mentions = s.mention_count(c);
        let name: SharedString = s.channel_name(c).into();
        let is_thread = ch.kind.is_thread();
        let color = if selected {
            p.text
        } else if unread {
            p.header
        } else if muted {
            p.channel.opacity(0.45)
        } else {
            p.channel
        };
        let weak = self.session.downgrade();
        let weak2 = weak.clone();
        let guild = ch.guild_id;
        let kind = ch.kind;
        let row = div()
            .id(("ch", c.0))
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .h(px(if is_thread { 28. } else { 32. }))
            .ml(px(8. + depth as f32 * 16.))
            .mr(px(8.))
            .px(px(8.))
            .rounded(px(4.))
            .cursor_pointer()
            .when(selected, |d| d.bg(p.selected))
            .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
            .when(!is_thread, |d| d.child(icons::icon(channel_icon(kind), 18., color.opacity(0.8))))
            .when(is_thread, |d| d.child(div().w(px(10.)).h(px(12.)).border_l_1().border_b_1().border_color(p.text_faint).rounded_bl(px(6.)).mb(px(8.))))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(color)
                    .when(unread || selected, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .text_size(px(if is_thread { 14. } else { 15. }))
                    .child(name),
            )
            .when(mentions > 0, |d| d.child(badge(&p, mentions)))
            .when(kind.is_voice(), |d| {
                // Chat bubble: the voice channel's text chat. Always shown for
                // the channel we are in, else on hover.
                let w = self.session.downgrade();
                let in_it = session.voice.channel == Some(c);
                let viewing = session.nav.channel == Some(c) && !session.call.open;
                let chat_unread = !muted && s.is_unread(c);
                d.group(SharedString::from(format!("vc{c}"))).child(
                    div()
                        .id(("vc-chat", c.0))
                        .flex_none()
                        .p(px(2.))
                        .rounded(px(4.))
                        .when(!in_it && !viewing && !chat_unread, |d| d.invisible().group_hover(SharedString::from(format!("vc{c}")), |s| s.visible()))
                        .hover(|d| d.bg(p.hover))
                        .child(icons::icon(icons::MESSAGE_CIRCLE, 16., if viewing || chat_unread { p.text } else { p.text_muted }))
                        .tooltip(tooltip("Open Chat"))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            if let Some(s) = w.upgrade() {
                                s.update(cx, |s, cx| s.open_chat(c, cx));
                            }
                        }),
                )
            })
            .when(kind.is_voice() && ch.user_limit.unwrap_or(0) > 0, |d| {
                let n = s.voice_members(c).len();
                d.child(div().text_size(px(11.)).text_color(p.text_faint).child(SharedString::from(format!("{n}/{}", ch.user_limit.unwrap_or(0)))))
            })
            .when(unread && !selected, |d| {
                d.child(div().absolute().left(px(-8. - depth as f32 * 16.)).top_0().bottom_0().flex().items_center().child(div().w(px(4.)).h(px(8.)).rounded_r(px(4.)).bg(p.text)))
            })
            .on_click(move |_, _, cx| {
                if let Some(s) = weak.upgrade() {
                    s.update(cx, |s, cx| s.select_channel(c, cx));
                }
            })
            .context_menu(move |menu, _, _| {
                let (w1, w2, w3, w4) = (weak2.clone(), weak2.clone(), weak2.clone(), weak2.clone());
                let mut m = menu
                    .item(PopupMenuItem::new("Mark As Read").on_click(move |_, _, cx| {
                        if let Some(s) = w1.upgrade() {
                            let b = s.read(cx).backend.clone();
                            b.ack(cx, c);
                        }
                    }))
                    .item(PopupMenuItem::new(if muted { "Unmute Channel" } else { "Mute Channel" }).on_click(move |_, _, cx| {
                        if let Some(s) = w2.upgrade() {
                            let b = s.read(cx).backend.clone();
                            b.set_channel_muted(cx, c, !muted);
                        }
                    }));
                if kind.is_voice() {
                    m = m.item(PopupMenuItem::new("Open Chat").on_click(move |_, _, cx| {
                        if let Some(s) = w4.upgrade() {
                            s.update(cx, |s, cx| s.open_chat(c, cx));
                        }
                    }));
                }
                m.separator()
                    .item(PopupMenuItem::new("Open in Web View").on_click(move |_, _, cx| {
                        if let Some(s) = w3.upgrade() {
                            s.update(cx, |s, cx| s.open_in_web(guild, Some(c), cx));
                        }
                    }))
                    .item(PopupMenuItem::new("Copy Channel ID").on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(c.to_string()))))
            });
        let mut col = div().flex().flex_col().child(row);
        if kind.is_voice() {
            col = col.child(self.voice_members(s, c, cx));
        }
        col.into_any_element()
    }

    fn voice_members(&self, s: &Store, c: Id, cx: &Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let images = session.images.read(cx);
        let mut members: Vec<_> = s.voice_members(c).into_iter().cloned().collect();
        members.sort_by_key(|v| s.display_name(Some(v.guild_id.unwrap_or(Id(0))), v.user_id).to_lowercase());
        let mut col = div().flex().flex_col().pl(px(36.)).pr(px(8.)).pb(px(4.));
        let in_this_call = session.voice.channel == Some(c);
        for v in members {
            let user = s.users.get(&v.user_id).cloned().unwrap_or_default();
            let speaking = session.voice.speaking.contains(&v.user_id) || v.user_id == s.me.id && session.voice.self_speaking;
            let name: SharedString = s.display_name(v.guild_id, v.user_id).into();
            let uid = v.user_id;
            let weak = self.session.downgrade();
            let is_me = uid == s.me.id;
            col = col.child(
                div()
                    .id(("vm", uid.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .h(px(30.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .hover(|s| s.bg(p.hover))
                    .child(
                        div()
                            .rounded_full()
                            .border_2()
                            .border_color(if speaking { p.speaking } else { gpui::transparent_black() })
                            .child(avatar(images, &p, &user, 20., None, p.sidebar, speaking)),
                    )
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(14.)).text_color(if speaking { p.text } else { p.channel }).child(name))
                    .when(v.self_stream == Some(true), |d| {
                        let w = weak.clone();
                        d.child(
                            div()
                                .id(("live", uid.0))
                                .px(px(4.))
                                .rounded(px(3.))
                                .bg(p.danger)
                                .text_size(px(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.badge_fg)
                                .cursor_pointer()
                                .child("LIVE")
                                .tooltip(tooltip(if in_this_call { "Watch stream" } else { "Streaming (join the channel to watch)" }))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(s) = w.upgrade() {
                                        s.update(cx, |s, cx| {
                                            if s.voice.channel == Some(c) {
                                                if !is_me {
                                                    s.watch_stream(uid, cx);
                                                }
                                                s.show_call(true, cx);
                                            }
                                        });
                                    }
                                }),
                        )
                    })
                    .when(v.self_video, |d| d.child(icons::icon(icons::VIDEO, 14., p.text_faint)))
                    .when(v.self_mute || v.mute, |d| d.child(icons::icon(icons::MIC_OFF, 14., if v.mute { p.danger } else { p.text_faint })))
                    .when(v.self_deaf || v.deaf, |d| d.child(icons::icon(icons::HEADPHONES_OFF, 14., if v.deaf { p.danger } else { p.text_faint })))
                    .context_menu(move |menu, _, cx| {
                            if is_me {
                                return menu.label("Your volume is set in Voice & Audio settings");
                            }
                            let cur = cx.global::<crate::settings::UiSettings>().user_volumes.get(&uid.to_string()).copied().unwrap_or(1.0);
                            let mut m = menu.label("User Volume");
                            for vol in [0.0f32, 0.25, 0.5, 1.0, 1.5, 2.0] {
                                let w = weak.clone();
                                m = m.item(PopupMenuItem::new(format!("{}%", (vol * 100.) as u32)).checked((cur - vol).abs() < 0.01).on_click(move |_, _, cx| {
                                    if let Some(s) = w.upgrade() {
                                        s.update(cx, |s, cx| s.set_user_volume(uid, vol, cx));
                                    }
                                }));
                            }
                            m
                    }),
            );
        }
        col.into_any_element()
    }

    fn guild_list(&self, g: Id, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let tree = s.channel_tree(g);
        let collapsed = s.guild_settings.get(&g).map(|x| x.collapsed_channels.clone()).unwrap_or_default();
        let mut col = div().flex().flex_col().gap(px(2.)).pt(px(8.)).pb(px(12.));
        let push_channel = |col: gpui::Div, c: Id| -> gpui::Div {
            let mut col = col.child(self.channel_row(&s, c, 0, cx));
            for t in active_threads(&s, c) {
                col = col.child(self.channel_row(&s, t, 1, cx));
            }
            col
        };
        for c in &tree.uncategorized {
            col = push_channel(col, *c);
        }
        for (cat, kids) in &tree.categories {
            let is_collapsed = collapsed.contains(cat);
            let name: SharedString = s.channel_name(*cat).to_uppercase().into();
            let weak = self.session.downgrade();
            let cat_id = *cat;
            col = col.child(
                div()
                    .id(("cat", cat.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.))
                    .pt(px(16.))
                    .pb(px(4.))
                    .px(px(4.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.channel)
                    .hover(|s| s.text_color(p.text))
                    .child(icons::icon(if is_collapsed { icons::CHEVRON_RIGHT } else { icons::CHEVRON_DOWN }, 12., p.channel))
                    .child(name)
                    .on_click(move |_, _, cx| {
                        if let Some(s) = weak.upgrade() {
                            let b = s.read(cx).backend.clone();
                            b.set_category_collapsed(cx, g, cat_id, !is_collapsed);
                        }
                    }),
            );
            for c in kids {
                // Collapsed: still show the selected, unread or occupied ones.
                let show = !is_collapsed
                    || session.nav.channel == Some(*c)
                    || s.is_unread(*c) && !s.is_channel_muted(*c)
                    || !s.voice_members(*c).is_empty();
                if show {
                    col = push_channel(col, *c);
                }
            }
        }
        drop(s);
        col.into_any_element()
    }

    fn home_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let friends_selected = session.nav.guild.is_none() && session.nav.channel.is_none();
        let pending = s.relationships.values().filter(|r| r.kind == corvid_discord::model::RelationshipKind::Incoming).count() as u32;
        let weak = self.session.downgrade();
        let mut col = div().flex().flex_col().gap(px(2.)).py(px(8.)).child(
            div()
                .id("friends")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .h(px(42.))
                .mx(px(8.))
                .px(px(12.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(friends_selected, |d| d.bg(p.selected))
                .when(!friends_selected, |d| d.hover(|s| s.bg(p.hover)))
                .child(icons::icon(icons::USERS, 20., p.text))
                .child(div().flex_1().font_weight(FontWeight::MEDIUM).child("Friends"))
                .when(pending > 0, |d| d.child(badge(&p, pending)))
                .on_click(move |_, _, cx| {
                    if let Some(s) = weak.upgrade() {
                        s.update(cx, |s, cx| s.show_friends(cx));
                    }
                }),
        );
        col = col.child(div().px(px(18.)).pt(px(16.)).pb(px(4.)).text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.channel).child("DIRECT MESSAGES"));
        for c in s.private_channels_sorted() {
            let Some(ch) = s.channels.get(&c) else { continue };
            let selected = session.nav.channel == Some(c);
            let unread = s.is_unread(c) && !s.is_channel_muted(c);
            let mentions = s.mention_count(c);
            let name: SharedString = s.channel_name(c).into();
            // A call going on: green phone; ringing us: a bell.
            let in_call_here = session.voice.channel == Some(c);
            let call_on = !s.voice_members(c).is_empty();
            let rings_me = s.calls.get(&c).is_some_and(|k| k.is_ringing(s.me.id)) && !in_call_here;
            let (icon, sub): (AnyElement, Option<SharedString>) = if ch.kind == ChannelKind::GroupDm {
                let icon = div().size(px(32.)).rounded_full().bg(p.accent).flex().items_center().justify_center().child(icons::icon(icons::USERS, 18., p.accent_fg)).into_any_element();
                (icon, Some(format!("{} Members", ch.recipient_ids.len() + 1).into()))
            } else {
                let u = ch.recipient_ids.first().copied().unwrap_or_default();
                let user = s.users.get(&u).cloned().unwrap_or_default();
                let pres = s.presences.get(&u);
                let st = pres.map(|p| p.status).unwrap_or_default();
                let sub = pres.and_then(|p| p.custom_status()).map(|x| SharedString::from(x.to_owned()));
                (avatar(images, &p, &user, 32., Some(st), if selected { p.selected } else { p.sidebar }, false), sub)
            };
            let weak = self.session.downgrade();
            col = col.child(
                div()
                    .id(("dm", c.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .h(px(44.))
                    .mx(px(8.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(p.selected))
                    .when(!selected, |d| d.hover(|s| s.bg(p.hover)))
                    .child(icon)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(if selected || unread { p.text } else { p.channel })
                                    .when(unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                                    .child(name),
                            )
                            .when_some(sub, |d, sub| d.child(div().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(12.)).text_color(p.text_faint).child(sub))),
                    )
                    .when(call_on || rings_me, |d| {
                        let tip = if rings_me { "Incoming call" } else if in_call_here { "You're in this call" } else { "Call in progress — open the DM to join" };
                        d.child(
                            div()
                                .id(("dm-call", c.0))
                                .debug_selector(move || format!("dm-call-{c}"))
                                .flex_none()
                                .child(icons::icon(if rings_me { icons::BELL } else { icons::PHONE }, 16., p.success))
                                .tooltip(tooltip(tip)),
                        )
                    })
                    .when(mentions > 0, |d| d.child(badge(&p, mentions)))
                    .on_click(move |_, _, cx| {
                        if let Some(s) = weak.upgrade() {
                            s.update(cx, |s, cx| s.select_channel(c, cx));
                        }
                    }),
            );
        }
        col.into_any_element()
    }

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let Some(g) = session.nav.guild else {
            return div()
                .h(px(48.))
                .flex_none()
                .flex()
                .items_center()
                .px(px(10.))
                .border_b_1()
                .border_color(p.rail)
                .child(
                    div()
                        .id("find-dm")
                        .w_full()
                        .h(px(28.))
                        .rounded(px(4.))
                        .bg(p.rail)
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .text_size(px(13.))
                        .text_color(p.text_faint)
                        .cursor_pointer()
                        .child("Find or start a conversation")
                        .on_click(cx.listener(|this, _, _, cx| this.session.update(cx, |_, cx| cx.emit(UiRequest::QuickSwitcher)))),
                )
                .into_any_element();
        };
        let s = session.store();
        let Some(guild) = s.guilds.get(&g) else { return div().into_any_element() };
        let name: SharedString = guild.name.clone().into();
        let banner = guild.banner.as_ref().map(|b| format!("https://cdn.discordapp.com/banners/{}/{b}.webp?size=480", guild.id));
        let images = session.images.read(cx);
        let banner_img = banner.and_then(|u| images.get(&u));
        let muted = s.guild_settings.get(&g).is_some_and(|x| x.muted);
        let boosted = guild.premium_tier > 0;
        drop(s);
        let weak = self.session.downgrade();
        let menu = Button::new("guild-menu")
            .ghost()
            .compact()
            .icon(gpui_component::Icon::empty().path(icons::CHEVRON_DOWN))
            .dropdown_menu(move |menu, _, _| {
                let (w1, w2, w3) = (weak.clone(), weak.clone(), weak.clone());
                menu.item(PopupMenuItem::new("Mark As Read").on_click(move |_, _, cx| {
                    if let Some(s) = w1.upgrade() {
                        let b = s.read(cx).backend.clone();
                        b.ack_guild(cx, g);
                    }
                }))
                .item(PopupMenuItem::new(if muted { "Unmute Server" } else { "Mute Server" }).on_click(move |_, _, cx| {
                    if let Some(s) = w2.upgrade() {
                        let b = s.read(cx).backend.clone();
                        b.set_guild_muted(cx, g, !muted);
                    }
                }))
                .separator()
                .item(PopupMenuItem::new("Server Settings (web view)").on_click(move |_, _, cx| {
                    if let Some(s) = w3.upgrade() {
                        s.update(cx, |s, cx| s.open_in_web(Some(g), None, cx));
                    }
                }))
                .item(PopupMenuItem::new("Copy Server ID").on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(g.to_string()))))
            });
        let title = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .h(px(48.))
            .px(px(16.))
            .when(boosted, |d| d.child(icons::icon(icons::BADGE_CHECK, 16., p.accent)))
            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().font_weight(FontWeight::BOLD).text_color(p.header).child(name))
            .child(menu);
        match banner_img {
            Some(l) => div()
                .relative()
                .flex_none()
                .h(px(135.))
                .overflow_hidden()
                .child(img(l.image).w_full().h(px(135.)).object_fit(ObjectFit::Cover))
                .child(div().absolute().top_0().left_0().right_0().bg(gpui::black().opacity(0.35)).child(title))
                .into_any_element(),
            None => div().flex_none().border_b_1().border_color(p.rail).child(title).into_any_element(),
        }
    }

    fn voice_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = pal(cx);
        let session = self.session.read(cx);
        let ch = session.voice.channel?;
        let s = session.store();
        let where_: SharedString = match session.voice.guild.and_then(|g| s.guilds.get(&g)) {
            Some(g) => format!("{} / {}", s.channel_name(ch), g.name).into(),
            None => s.channel_name(ch).into(),
        };
        drop(s);
        let (label, color) = match &session.voice.status {
            VoiceStatus::Connected => ("Voice Connected", p.success),
            VoiceStatus::Connecting => ("Connecting…", p.warning),
            VoiceStatus::Failed(_) => ("Connection failed", p.danger),
            VoiceStatus::Idle => ("Disconnected", p.text_faint),
        };
        let ping = session.voice.ping.map(|ms| format!("{ms} ms"));
        let e2ee = session.voice.e2ee;
        let camera = session.voice.camera;
        let sharing = session.call.sharing(session.store().me.id).is_some();
        let call_open = session.call.open;
        let w1 = self.session.downgrade();
        let w2 = self.session.downgrade();
        let tip: SharedString = match (&ping, e2ee) {
            (Some(ms), Some(Some(v))) => format!("Ping {ms} · end-to-end encrypted (DAVE v{v})").into(),
            (Some(ms), Some(None)) => format!("Ping {ms} · transport encryption only").into(),
            (Some(ms), None) => format!("Ping {ms}").into(),
            _ => "Connecting".into(),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .px(px(8.))
                .py(px(8.))
                .border_b_1()
                .border_color(p.divider)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("voice-status")
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .tooltip(tooltip(tip))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .child(icons::icon(icons::SIGNAL_HIGH, 16., color))
                                        .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(color).child(label))
                                        .when(matches!(e2ee, Some(Some(_))), |d| d.child(icons::icon(icons::LOCK, 12., p.success)))
                                        .when(sharing, |d| d.child(div().ml(px(2.)).px(px(4.)).rounded(px(3.)).bg(p.danger).text_size(px(10.)).font_weight(FontWeight::BOLD).text_color(p.badge_fg).child("LIVE"))),
                                )
                                .child(div().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(12.)).text_color(p.text_muted).child(where_)),
                        )
                        .child(icon_button("voice-leave", icons::PHONE_OFF, 18., p.text, p.hover, "Disconnect", move |_, _, cx| {
                            if let Some(s) = w1.upgrade() {
                                s.update(cx, |s, cx| s.leave_voice(cx));
                            }
                        })),
                )
                .child({
                    let btn = |id: &'static str, icon: &'static str, label: &'static str, on: bool, tip: &'static str, f: fn(&mut Session, &mut Context<Session>)| {
                        let w = w2.clone();
                        div()
                            .id(id)
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(6.))
                            .h(px(32.))
                            .rounded(px(4.))
                            .bg(if on { p.success } else { p.input })
                            .text_color(if on { p.badge_fg } else { p.text })
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.85))
                            .text_size(px(13.))
                            .child(icons::icon(icon, 16., if on { p.badge_fg } else { p.text }))
                            .when(!label.is_empty(), |d| d.child(label))
                            .tooltip(tooltip(tip))
                            .on_click(move |_, _, cx| {
                                if let Some(s) = w.upgrade() {
                                    s.update(cx, |s, cx| f(s, cx));
                                }
                            })
                    };
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .child(btn("voice-video", icons::VIDEO, "Video", camera, if camera { "Turn off camera" } else { "Turn on camera" }, |s, cx| {
                            s.toggle_camera(cx);
                            s.show_call(true, cx);
                        }))
                        .child(btn("voice-screen", icons::SCREEN_SHARE, "Screen", sharing, if sharing { "Stop sharing your screen" } else { "Share your screen" }, |s, cx| {
                            let me = s.me();
                            if s.call.sharing(me).is_some() {
                                s.stop_share(cx);
                            } else {
                                s.start_share(cx);
                                s.show_call(true, cx);
                            }
                        }))
                        .child(btn("voice-call", icons::USERS, "", call_open, if call_open { "Back to chat" } else { "Show call" }, |s, cx| {
                            let open = !s.call.open;
                            s.show_call(open, cx);
                        }))
                })
                .into_any_element(),
        )
    }

    fn user_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let me = s.me.clone();
        let status = s.presences.get(&me.id).map(|x| x.status).unwrap_or(s.status);
        let custom = s.presences.get(&me.id).and_then(|x| x.custom_status()).map(|x| x.to_owned());
        let (mute, deaf) = (session.voice.mute, session.voice.deaf);
        let av = avatar(images, &p, &me, 32., Some(status), p.panel, false);
        drop(s);
        let w_mute = self.session.downgrade();
        let w_deaf = self.session.downgrade();
        let w_set = self.session.downgrade();
        let w_status = self.session.downgrade();
        let name: SharedString = me.display_name().to_owned().into();
        let sub: SharedString = custom.unwrap_or_else(|| me.username.clone()).into();
        let status_btn = div()
            .id("me")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .flex_1()
            .min_w_0()
            .p(px(4.))
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(p.hover))
            .child(av)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).overflow_hidden().whitespace_nowrap().text_ellipsis().child(name))
                    .child(div().text_size(px(12.)).text_color(p.text_muted).overflow_hidden().whitespace_nowrap().text_ellipsis().child(sub)),
            )
            .context_menu(move |menu, _, _| {
                let mut m = menu.label("Set status");
                for st in [Status::Online, Status::Idle, Status::Dnd, Status::Invisible] {
                    let w = w_status.clone();
                    m = m.item(PopupMenuItem::new(status_label(st)).checked(st == status).on_click(move |_, _, cx| {
                        if let Some(s) = w.upgrade() {
                            s.read(cx).backend.set_status(st);
                        }
                    }));
                }
                m
            });
        let _ = presence_dot;
        div()
            .flex()
            .flex_col()
            .flex_none()
            .bg(p.panel)
            .children(self.voice_panel(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(52.))
                    .px(px(8.))
                    .gap(px(2.))
                    .child(status_btn)
                    .child(device_menu(div().id("mute-wrap").child(icon_button("mute", if mute { icons::MIC_OFF } else { icons::MIC }, 18., if mute { p.danger } else { p.text_muted }, p.hover, if mute { "Unmute" } else { "Mute" }, move |_, _, cx| {
                        if let Some(s) = w_mute.upgrade() {
                            s.update(cx, |s, cx| s.toggle_mute(cx));
                        }
                    })), self.session.downgrade(), true))
                    .child(device_menu(div().id("deafen-wrap").child(icon_button(
                        "deafen",
                        if deaf { icons::HEADPHONES_OFF } else { icons::HEADPHONES },
                        18.,
                        if deaf { p.danger } else { p.text_muted },
                        p.hover,
                        if deaf { "Undeafen" } else { "Deafen" },
                        move |_, _, cx| {
                            if let Some(s) = w_deaf.upgrade() {
                                s.update(cx, |s, cx| s.toggle_deaf(cx));
                            }
                        },
                    )), self.session.downgrade(), false))
                    .child(icon_button("settings", icons::SETTINGS, 18., p.text_muted, p.hover, "User Settings", move |_, _, cx| {
                        if let Some(s) = w_set.upgrade() {
                            s.update(cx, |_, cx| cx.emit(UiRequest::OpenSettings));
                        }
                    })),
            )
            .into_any_element()
    }
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p: Pal = pal(cx);
        let guild = self.session.read(cx).nav.guild;
        let list = match guild {
            Some(g) => self.guild_list(g, cx),
            None => self.home_list(cx),
        };
        div()
            .flex()
            .flex_col()
            .w(px(240.))
            .h_full()
            .flex_none()
            .bg(p.sidebar)
            .child(self.header(cx))
            .child(div().id("channels").track_scroll(&self.scroll).overflow_y_scroll().flex_1().min_h_0().child(list))
            .child(self.user_panel(cx))
    }
}

/// Right-click on the mute / deafen buttons: pick the input / output device
/// (like Discord's arrow menu). Listed fresh each time the menu opens.
fn device_menu(el: gpui::Stateful<gpui::Div>, session: gpui::WeakEntity<Session>, input: bool) -> impl IntoElement {
    el.context_menu(move |menu, _, cx| {
        let current = {
            let v = &cx.global::<crate::settings::UiSettings>().voice;
            if input { v.input_device.clone() } else { v.output_device.clone() }
        };
        let mut m = menu.label(if input { "Input Device" } else { "Output Device" });
        let list = match crate::ui::settings_view::guarded(corvid_voice::devices) {
            Ok((ins, outs)) => if input { ins } else { outs },
            Err(e) => {
                return m.label(SharedString::from(format!("Couldn't list devices: {e}")));
            }
        };
        let mut entries: Vec<(Option<String>, String)> = vec![(None, "Default".into())];
        entries.extend(list.into_iter().map(|d| (Some(d.name), d.description)));
        for (name, desc) in entries {
            let checked = name == current;
            let w = session.clone();
            m = m.item(PopupMenuItem::new(desc).checked(checked).on_click(move |_, _, cx| {
                if let Some(s) = w.upgrade() {
                    let name = name.clone();
                    s.update(cx, |s, cx| s.set_audio_device(input, name, cx));
                }
            }));
        }
        m.separator().item(PopupMenuItem::new("Voice Settings").on_click({
            let w = session.clone();
            move |_, _, cx| {
                if let Some(s) = w.upgrade() {
                    s.update(cx, |_, cx| cx.emit(UiRequest::OpenSettings));
                }
            }
        }))
    })
}
