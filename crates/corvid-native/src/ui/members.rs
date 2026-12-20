//! Member list: hoisted roles / online / offline groups, presence, custom
//! status. Virtualized (uniform rows); asks the gateway for the visible range.
// SPDX-License-Identifier: MIT

use crate::session::{Changes, Session};
use crate::theme::{pal, rgb_u32};
use crate::ui::widgets::avatar;
use corvid_discord::model::{ChannelKind, Id, Status};
use corvid_discord::store::MemberListItem;
use corvid_discord::Store;
use gpui::{div, prelude::*, px, uniform_list, AnyElement, Context, Entity, FontWeight, SharedString, UniformListScrollHandle, Window};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq)]
enum Row {
    Group(String),
    Member(Id),
}

pub struct MemberListView {
    session: Entity<Session>,
    rows: Vec<Row>,
    key: Option<(Option<Id>, Id)>,
    scroll: UniformListScrollHandle,
    hovered: Option<Id>,
    requested: Option<u32>,
    _subs: Vec<gpui::Subscription>,
}

const ROW_H: f32 = 44.;

fn group_label(s: &Store, guild: Option<Id>, id: &str, count: u32) -> String {
    let name = match id {
        "online" => "Online".to_owned(),
        "offline" => "Offline".to_owned(),
        r => r
            .parse::<u64>()
            .ok()
            .and_then(|r| guild.and_then(|g| s.guilds.get(&g)).and_then(|g| g.roles.iter().find(|x| x.id.0 == r)).map(|x| x.name.clone()))
            .unwrap_or_else(|| r.to_owned()),
    };
    format!("{} — {count}", name.to_uppercase())
}

/// Rows for a channel: the gateway's lazy list when we have one, otherwise
/// grouped from the members/presences we know (DMs, before the first sync).
fn build(s: &Store, guild: Option<Id>, channel: Id) -> Vec<Row> {
    if let Some(g) = guild
        && let Some(ml) = s.member_lists.get(&g).filter(|m| !m.items.is_empty())
    {
        return ml
            .items
            .iter()
            .map(|it| match it {
                MemberListItem::Group { id, count } => Row::Group(group_label(s, guild, id, *count)),
                MemberListItem::Member(u) => Row::Member(*u),
            })
            .collect();
    }
    let users: Vec<Id> = match guild {
        Some(g) => s.members.get(&g).map(|m| m.keys().copied().collect()).unwrap_or_default(),
        None => {
            let mut v: Vec<Id> = s.channels.get(&channel).map(|c| c.recipient_ids.clone()).unwrap_or_default();
            v.push(s.me.id);
            v
        }
    };
    let status = |u: &Id| if *u == s.me.id { s.status } else { s.presences.get(u).map(|p| p.status).unwrap_or_default() };
    let mut online: Vec<Id> = users.iter().copied().filter(|u| !matches!(status(u), Status::Offline | Status::Invisible)).collect();
    let mut offline: Vec<Id> = users.iter().copied().filter(|u| matches!(status(u), Status::Offline | Status::Invisible)).collect();
    let key = |u: &Id| s.display_name(guild, *u).to_lowercase();
    online.sort_by_key(key);
    offline.sort_by_key(key);
    let mut rows = vec![];
    if !online.is_empty() {
        rows.push(Row::Group(format!("ONLINE — {}", online.len())));
        rows.extend(online.into_iter().map(Row::Member));
    }
    if !offline.is_empty() {
        rows.push(Row::Group(format!("OFFLINE — {}", offline.len())));
        rows.extend(offline.into_iter().map(Row::Member));
    }
    rows
}

impl MemberListView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let sub = cx.subscribe(&session, |this, _, ch: &Changes, cx| {
            if ch.all || ch.nav || ch.member_list || ch.members || ch.presence || ch.guilds {
                this.refresh(cx);
            }
        });
        let images = session.read(cx).images.clone();
        let sub2 = cx.observe(&images, |_, _, cx| cx.notify());
        let mut this = MemberListView { session, rows: vec![], key: None, scroll: UniformListScrollHandle::new(), hovered: None, requested: None, _subs: vec![sub, sub2] };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let Some(ch) = session.nav.channel else {
            self.rows.clear();
            self.key = None;
            cx.notify();
            return;
        };
        let s = session.store();
        let guild = s.channels.get(&ch).and_then(|c| c.guild_id);
        let rows = build(&s, guild, ch);
        drop(s);
        if self.key != Some((guild, ch)) {
            self.key = Some((guild, ch));
            self.requested = None;
        }
        if rows != self.rows {
            self.rows = rows;
            cx.notify();
        }
    }

    fn request_range(&mut self, range: &Range<usize>, cx: &mut Context<Self>) {
        let Some((Some(g), ch)) = self.key else { return };
        // Discord's lazy list works in 100-row pages.
        let start = (range.start / 100 * 100) as u32;
        if self.requested == Some(start) {
            return;
        }
        self.requested = Some(start);
        self.session.read(cx).backend.member_list_range(g, ch, start);
    }

    fn row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let Some(row) = self.rows.get(ix) else { return div().into_any_element() };
        match row {
            Row::Group(label) => div()
                .h(px(ROW_H))
                .flex()
                .items_end()
                .px(px(16.))
                .pb(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.channel)
                .child(SharedString::from(label.clone()))
                .into_any_element(),
            Row::Member(u) => {
                let u = *u;
                let session = self.session.read(cx);
                let s = session.store();
                let images = session.images.read(cx);
                let guild = self.key.and_then(|k| k.0);
                let user = s.users.get(&u).cloned().unwrap_or_else(|| corvid_discord::model::User { id: u, ..Default::default() });
                let pres = s.presences.get(&u);
                let status = if u == s.me.id { s.status } else { pres.map(|x| x.status).unwrap_or_default() };
                let offline = matches!(status, Status::Offline | Status::Invisible);
                let name = s.display_name(guild, u);
                let color = guild.and_then(|g| s.member_color(g, u)).map(rgb_u32).unwrap_or(p.text_muted);
                let sub: Option<String> = pres.and_then(|x| {
                    x.custom_status().map(|c| c.to_owned()).or_else(|| {
                        x.activities.iter().find(|a| a.kind != 4).map(|a| {
                            let verb = match a.kind {
                                0 => "Playing",
                                1 => "Streaming",
                                2 => "Listening to",
                                3 => "Watching",
                                5 => "Competing in",
                                _ => "",
                            };
                            format!("{verb} {}", a.name)
                        })
                    })
                });
                let hovered = self.hovered == Some(u);
                let av = avatar(images, &p, &user, 32., Some(status), p.panel, hovered);
                let bot = user.bot;
                drop(s);
                let w = self.session.downgrade();
                div()
                    .id(("member", u.0))
                    .h(px(ROW_H))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .mx(px(8.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .when(offline, |d| d.opacity(0.4))
                    .child(av)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(div().overflow_hidden().whitespace_nowrap().text_ellipsis().font_weight(FontWeight::MEDIUM).text_color(color).child(SharedString::from(name)))
                                    .when(bot, |d| d.child(div().px(px(4.)).rounded(px(3.)).bg(p.accent).text_color(p.accent_fg).text_size(px(10.)).font_weight(FontWeight::BOLD).child("BOT"))),
                            )
                            .when_some(sub, |d, sub| d.child(div().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(sub)))),
                    )
                    .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                        let new = if *h { Some(u) } else { this.hovered.filter(|x| *x != u) };
                        if new != this.hovered {
                            this.hovered = new;
                            cx.notify();
                        }
                    }))
                    .on_click(move |_, _, cx| {
                        let Some(s) = w.upgrade() else { return };
                        // Discord: clicking a member opens their profile.
                        s.update(cx, |s, cx| {
                            let guild = s.nav.guild;
                            cx.emit(crate::session::UiRequest::Profile { user: u, guild });
                        });
                    })
                    .into_any_element()
            }
        }
    }
}

impl Render for MemberListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let private_dm = {
            let session = self.session.read(cx);
            let s = session.store();
            self.key.and_then(|(_, c)| s.channels.get(&c)).is_some_and(|c| c.kind == ChannelKind::Dm)
        };
        if private_dm {
            return div().into_any_element();
        }
        let n = self.rows.len();
        div()
            .w(px(240.))
            .h_full()
            .flex_none()
            .bg(p.panel)
            .child(
                uniform_list(
                    "members",
                    n,
                    cx.processor(|this, range: Range<usize>, _window, cx| {
                        this.request_range(&range, cx);
                        range.map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .pt(px(8.))
                .size_full(),
            )
            .into_any_element()
    }
}
