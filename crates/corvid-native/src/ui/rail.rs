//! Guild rail: home, unread DMs, guilds and folders.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::{Changes, Session};
use crate::settings::UiSettings;
use crate::theme::{pal, rgb_u32, Pal};
use crate::ui::widgets::{avatar, badge, guild_icon, tooltip};
use corvid_discord::model::{GuildFolder, Id};
use gpui::{div, prelude::*, px, AnyElement, Context, Entity, ScrollHandle, SharedString, Window};
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};

pub struct GuildRail {
    session: Entity<Session>,
    hovered: Option<Id>,
    scroll: ScrollHandle,
    _subs: Vec<gpui::Subscription>,
}

impl GuildRail {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let sub = cx.subscribe(&session, |_, _, ch: &Changes, cx| {
            if ch.sidebar() || !ch.messages.is_empty() {
                cx.notify();
            }
        });
        let images = session.read(cx).images.clone();
        let sub2 = cx.observe(&images, |_, _, cx| cx.notify());
        GuildRail { session, hovered: None, scroll: ScrollHandle::new(), _subs: vec![sub, sub2] }
    }

    fn pill(p: &Pal, selected: bool, hovered: bool, unread: bool) -> AnyElement {
        let h = if selected {
            40.
        } else if hovered {
            20.
        } else if unread {
            8.
        } else {
            0.
        };
        div()
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .flex()
            .items_center()
            .child(div().w(px(4.)).h(px(h)).rounded_r(px(4.)).bg(p.text))
            .into_any_element()
    }

    fn guild_item(&self, g: Id, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let Some(guild) = s.guilds.get(&g) else { return div().into_any_element() };
        let selected = session.nav.guild == Some(g);
        let hovered = self.hovered == Some(g);
        let unread = s.guild_unread(g);
        let mentions = s.guild_mentions(g);
        let muted = s.guild_settings.get(&g).is_some_and(|x| x.muted);
        let radius = if selected || hovered { 16. } else { 24. };
        let name: SharedString = guild.name.clone().into();
        let icon = guild_icon(images, &p, guild, 48., radius, hovered);
        let weak = self.session.downgrade();
        let weak2 = weak.clone();
        drop(s);
        div()
            .id(("guild", g.0))
            .relative()
            .w_full()
            .h(px(48.))
            .flex()
            .justify_center()
            .child(Self::pill(&p, selected, hovered, unread))
            .child(
                div()
                    .relative()
                    .size(px(48.))
                    .opacity(if muted && !selected { 0.6 } else { 1. })
                    .child(icon)
                    .when(mentions > 0, |d| {
                        d.child(div().absolute().right(px(-4.)).bottom(px(-4.)).p(px(3.)).rounded_full().bg(p.rail).child(badge(&p, mentions)))
                    }),
            )
            .cursor_pointer()
            .tooltip(tooltip(name))
            .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                let new = if *h { Some(g) } else { this.hovered.filter(|x| *x != g) };
                if new != this.hovered {
                    this.hovered = new;
                    cx.notify();
                }
            }))
            .on_click(move |_, _, cx| {
                if let Some(s) = weak.upgrade() {
                    s.update(cx, |s, cx| s.select_guild(Some(g), cx));
                }
            })
            .context_menu(move |menu, _, _| {
                let (w1, w2, w3) = (weak2.clone(), weak2.clone(), weak2.clone());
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
                .item(PopupMenuItem::new("Open in Web View").on_click(move |_, _, cx| {
                    if let Some(s) = w3.upgrade() {
                        s.update(cx, |s, cx| s.open_in_web(Some(g), None, cx));
                    }
                }))
                .item(PopupMenuItem::new("Copy Server ID").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(g.to_string()));
                }))
            })
            .into_any_element()
    }

    fn folder(&self, f: &GuildFolder, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let fid = f.id.unwrap_or(0);
        let open = cx.global::<UiSettings>().open_folders.contains(&fid);
        let color = f.color.map(rgb_u32).unwrap_or(p.folder);
        let (unread, mentions, selected_inside) = {
            let session = self.session.read(cx);
            let s = session.store();
            (
                f.guild_ids.iter().any(|g| s.guild_unread(*g)),
                f.guild_ids.iter().map(|g| s.guild_mentions(*g)).sum::<u32>(),
                f.guild_ids.iter().any(|g| session.nav.guild == Some(*g)),
            )
        };
        let name: SharedString = f.name.clone().unwrap_or_else(|| "Folder".into()).into();
        let data_dir = self.session.read(cx).backend.data_dir.clone();
        let toggle = move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut gpui::App| {
            let s = cx.global_mut::<UiSettings>();
            if let Some(i) = s.open_folders.iter().position(|x| *x == fid) {
                s.open_folders.remove(i);
            } else {
                s.open_folders.push(fid);
            }
            s.save(&data_dir);
            cx.refresh_windows();
        };
        let header = if open {
            div().size(px(48.)).rounded(px(16.)).flex().items_center().justify_center().child(icons::icon(icons::FOLDER, 22., color)).into_any_element()
        } else {
            let session = self.session.read(cx);
            let s = session.store();
            let images = session.images.read(cx);
            let mut grid = div().size(px(48.)).rounded(px(16.)).bg(color.opacity(0.25)).p(px(6.)).flex().flex_row().flex_wrap().gap(px(4.));
            for g in f.guild_ids.iter().take(4) {
                if let Some(guild) = s.guilds.get(g) {
                    grid = grid.child(guild_icon(images, &p, guild, 16., 8., false));
                }
            }
            grid.into_any_element()
        };
        let head = div()
            .id(("folder", fid as u64))
            .relative()
            .w_full()
            .h(px(48.))
            .flex()
            .justify_center()
            .when(!open, |d| d.child(Self::pill(&p, selected_inside, false, unread)))
            .child(header)
            .when(!open && mentions > 0, |d| {
                d.child(div().absolute().right(px(8.)).bottom(px(-4.)).p(px(3.)).rounded_full().bg(p.rail).child(badge(&p, mentions)))
            })
            .cursor_pointer()
            .tooltip(tooltip(name))
            .on_click(toggle);
        if !open {
            return head.into_any_element();
        }
        let mut inner = div().flex().flex_col().gap(px(8.)).w_full().pb(px(8.)).child(head);
        for g in &f.guild_ids {
            inner = inner.child(self.guild_item(*g, cx));
        }
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(div().w(px(56.)).rounded(px(16.)).bg(color.opacity(0.15)).child(inner))
            .into_any_element()
    }
}

impl Render for GuildRail {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let (home_selected, rail, dm_unread) = {
            let session = self.session.read(cx);
            let s = session.store();
            let dms: Vec<(Id, u32)> = s
                .private_channels_sorted()
                .into_iter()
                .filter(|c| s.is_unread(*c) && !s.is_channel_muted(*c))
                .map(|c| (c, s.mention_count(c)))
                .take(5)
                .collect();
            (session.nav.guild.is_none(), s.guild_rail(), dms)
        };
        let weak = self.session.downgrade();
        let home_hover = self.hovered == Some(Id(0));
        let home = div()
            .id("home")
            .relative()
            .w_full()
            .h(px(48.))
            .flex()
            .justify_center()
            .child(Self::pill(&p, home_selected, home_hover, false))
            .child(
                div()
                    .size(px(48.))
                    .rounded(px(if home_selected || home_hover { 16. } else { 24. }))
                    .bg(if home_selected || home_hover { p.accent } else { p.chat })
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icons::icon(icons::MESSAGE_CIRCLE, 24., if home_selected || home_hover { p.accent_fg } else { p.text })),
            )
            .cursor_pointer()
            .tooltip(tooltip("Direct Messages"))
            .on_hover(cx.listener(|this, h: &bool, _, cx| {
                this.hovered = if *h { Some(Id(0)) } else { None };
                cx.notify();
            }))
            .on_click(move |_, _, cx| {
                if let Some(s) = weak.upgrade() {
                    s.update(cx, |s, cx| s.select_guild(None, cx));
                }
            });
        let mut col = div()
            .id("rail-scroll")
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .py(px(12.))
            .w(px(72.))
            .h_full()
            .flex_none()
            .bg(p.rail)
            .child(home);
        // Unread DMs under home, like Discord.
        for (c, mentions) in dm_unread {
            let session = self.session.read(cx);
            let s = session.store();
            let images = session.images.read(cx);
            let ch = s.channels.get(&c);
            let user = ch.and_then(|ch| ch.recipient_ids.first()).and_then(|u| s.users.get(u)).cloned().unwrap_or_default();
            let name: SharedString = s.channel_name(c).into();
            let w = self.session.downgrade();
            let el = div()
                .id(("dm-unread", c.0))
                .relative()
                .size(px(48.))
                .cursor_pointer()
                .tooltip(tooltip(name))
                .child(avatar(images, &p, &user, 48., None, p.rail, false))
                .when(mentions > 0, |d| d.child(div().absolute().right(px(-4.)).bottom(px(-4.)).p(px(3.)).rounded_full().bg(p.rail).child(badge(&p, mentions))))
                .on_click(move |_, _, cx| {
                    if let Some(s) = w.upgrade() {
                        s.update(cx, |s, cx| s.select_channel(c, cx));
                    }
                });
            drop(s);
            col = col.child(el);
        }
        col = col.child(div().w(px(32.)).h(px(2.)).flex_none().rounded_full().bg(p.divider));
        for f in &rail {
            if f.id.is_none() {
                for g in &f.guild_ids {
                    col = col.child(self.guild_item(*g, cx));
                }
            } else {
                col = col.child(self.folder(f, cx));
            }
        }
        col
    }
}
