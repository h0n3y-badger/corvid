//! Friends page (home without a DM selected): Online / All / Pending /
//! Blocked tabs with message and call actions.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::{Changes, HomeTab, Session};
use crate::theme::pal;
use crate::ui::widgets::{avatar, icon_button, status_label};
use corvid_discord::model::{Id, RelationshipKind, Status};
use gpui::{div, prelude::*, px, AnyElement, Context, Entity, FontWeight, SharedString, Window};

pub struct HomeView {
    session: Entity<Session>,
    _subs: Vec<gpui::Subscription>,
}

impl HomeView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let sub = cx.subscribe(&session, |_, _, ch: &Changes, cx| {
            if ch.relationships || ch.presence || ch.nav || ch.all {
                cx.notify();
            }
        });
        let images = session.read(cx).images.clone();
        let sub2 = cx.observe(&images, |_, _, cx| cx.notify());
        HomeView { session, _subs: vec![sub, sub2] }
    }

    fn open_dm(&self, u: Id, cx: &mut gpui::App) {
        let backend = self.session.read(cx).backend.clone();
        let w = self.session.downgrade();
        backend.open_dm(cx, u, move |c, cx| {
            if let Some(s) = w.upgrade() {
                s.update(cx, |s, cx| s.select_channel(c, cx));
            }
        });
    }

    fn row(&self, u: Id, kind: RelationshipKind, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let user = s.users.get(&u).cloned().unwrap_or_default();
        let pres = s.presences.get(&u);
        let status = pres.map(|x| x.status).unwrap_or_default();
        let sub: String = match kind {
            RelationshipKind::Incoming => "Incoming Friend Request".into(),
            RelationshipKind::Outgoing => "Outgoing Friend Request".into(),
            RelationshipKind::Blocked => "Blocked".into(),
            _ => pres.and_then(|x| x.custom_status()).map(|x| x.to_owned()).unwrap_or_else(|| status_label(status).to_owned()),
        };
        let av = avatar(images, &p, &user, 32., (kind == RelationshipKind::Friend).then_some(status), p.chat, false);
        let name: SharedString = user.display_name().to_owned().into();
        let uname: SharedString = user.username.clone().into();
        drop(s);
        let mut actions = div().flex().flex_row().gap(px(8.));
        match kind {
            RelationshipKind::Friend => {
                actions = actions
                    .child(icon_button(("dm", u.0), icons::MESSAGE_CIRCLE, 18., p.text_muted, p.input, "Message", cx.listener(move |this, _, _, cx| this.open_dm(u, cx))))
                    .child(icon_button(("call", u.0), icons::PHONE, 18., p.text_muted, p.input, "Start Voice Call", cx.listener(move |this, _, _, cx| {
                        let backend = this.session.read(cx).backend.clone();
                        let w = this.session.downgrade();
                        backend.open_dm(cx, u, move |c, cx| {
                            if let Some(s) = w.upgrade() {
                                s.update(cx, |s, cx| {
                                    s.select_channel(c, cx);
                                    let b = s.backend.clone();
                                    b.ring(cx, c);
                                    s.join_voice(None, c, cx);
                                });
                            }
                        });
                    })));
            }
            RelationshipKind::Incoming | RelationshipKind::Outgoing => {
                // No relationship mutation API in corvid-discord yet: hand off to the web view.
                actions = actions.child(icon_button(("web", u.0), icons::EXTERNAL, 18., p.text_muted, p.input, "Accept / ignore in the web view", cx.listener(|this, _, _, cx| {
                    this.session.update(cx, |s, cx| s.open_in_web(None, None, cx));
                })));
            }
            _ => {}
        }
        div()
            .id(("friend", u.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.))
            .h(px(62.))
            .px(px(10.))
            .mx(px(20.))
            .border_t_1()
            .border_color(p.divider)
            .rounded(px(6.))
            .hover(|s| s.bg(p.hover))
            .cursor_pointer()
            .child(av)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().flex().flex_row().gap(px(6.)).items_end().child(div().font_weight(FontWeight::SEMIBOLD).child(name)).child(div().text_size(px(13.)).text_color(p.text_faint).child(uname)))
                    .child(div().text_size(px(13.)).text_color(p.text_muted).overflow_hidden().whitespace_nowrap().text_ellipsis().child(SharedString::from(sub))),
            )
            .child(actions)
            .when(kind == RelationshipKind::Friend, |d| d.on_click(cx.listener(move |this, _, _, cx| this.open_dm(u, cx))))
            .into_any_element()
    }
}

impl Render for HomeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let tab = self.session.read(cx).nav.home_tab;
        let (list, pending): (Vec<(Id, RelationshipKind)>, usize) = {
            let session = self.session.read(cx);
            let s = session.store();
            let mut v: Vec<(Id, RelationshipKind, String)> = s
                .relationships
                .values()
                .filter(|r| match tab {
                    HomeTab::Online => r.kind == RelationshipKind::Friend && s.presences.get(&r.user_id).is_some_and(|x| !matches!(x.status, Status::Offline | Status::Invisible)),
                    HomeTab::All => r.kind == RelationshipKind::Friend,
                    HomeTab::Pending => matches!(r.kind, RelationshipKind::Incoming | RelationshipKind::Outgoing),
                    HomeTab::Blocked => r.kind == RelationshipKind::Blocked,
                })
                .map(|r| (r.user_id, r.kind, s.users.get(&r.user_id).map(|u| u.display_name().to_lowercase()).unwrap_or_default()))
                .collect();
            v.sort_by(|a, b| a.2.cmp(&b.2));
            let pending = s.relationships.values().filter(|r| r.kind == RelationshipKind::Incoming).count();
            (v.into_iter().map(|(a, b, _)| (a, b)).collect(), pending)
        };
        let tab_btn = |t: HomeTab, label: &'static str, cx: &mut Context<Self>| {
            let selected = t == tab;
            div()
                .id(label)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(10.))
                .py(px(2.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_color(if selected { p.text } else { p.text_muted })
                .when(selected, |d| d.bg(p.selected))
                .hover(|s| s.bg(p.hover))
                .child(label)
                .when(t == HomeTab::Pending && pending > 0, |d| d.child(crate::ui::widgets::badge(&p, pending as u32)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.session.update(cx, |s, cx| {
                        s.nav.home_tab = t;
                        cx.emit(Changes { nav: true, ..Default::default() });
                    });
                }))
        };
        let title: SharedString = match tab {
            HomeTab::Online => format!("ONLINE — {}", list.len()),
            HomeTab::All => format!("ALL FRIENDS — {}", list.len()),
            HomeTab::Pending => format!("PENDING — {}", list.len()),
            HomeTab::Blocked => format!("BLOCKED — {}", list.len()),
        }
        .into();
        let mut rows = div().flex().flex_col();
        for (u, k) in list {
            rows = rows.child(self.row(u, k, cx));
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.chat)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .h(px(48.))
                    .flex_none()
                    .px(px(16.))
                    .border_b_1()
                    .border_color(p.rail)
                    .child(icons::icon(icons::USERS, 22., p.text_faint))
                    .child(div().font_weight(FontWeight::BOLD).child("Friends"))
                    .child(div().w(px(1.)).h(px(24.)).bg(p.divider))
                    .child(tab_btn(HomeTab::Online, "Online", cx))
                    .child(tab_btn(HomeTab::All, "All", cx))
                    .child(tab_btn(HomeTab::Pending, "Pending", cx))
                    .child(tab_btn(HomeTab::Blocked, "Blocked", cx)),
            )
            .child(div().px(px(30.)).pt(px(16.)).pb(px(8.)).text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.text_muted).child(title))
            .child(div().id("friends-scroll").overflow_y_scroll().flex_1().min_h_0().child(rows))
    }
}
