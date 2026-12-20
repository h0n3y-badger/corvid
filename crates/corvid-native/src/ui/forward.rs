//! "Forward" dialog: pick up to five channels / DMs you can post in, add an
//! optional message, send. Like Discord's forward modal.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::Session;
use crate::theme::pal;
use crate::ui::actions::CloseOverlay;
use crate::ui::widgets::channel_icon;
use corvid_discord::model::{perms, ChannelKind, Id};
use gpui::{div, prelude::*, px, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window};
use gpui_component::input::{Escape, Input, InputEvent, InputState};

pub struct ForwardClosed;

const MAX_TARGETS: usize = 5;

#[derive(Clone)]
struct Dest {
    channel: Id,
    label: String,
    sub: Option<String>,
    icon: &'static str,
}

pub struct ForwardView {
    session: Entity<Session>,
    channel: Id,
    message: Id,
    preview: String,
    search: Entity<InputState>,
    comment: Entity<InputState>,
    dests: Vec<Dest>,
    picked: Vec<Id>,
    sending: bool,
    error: Option<String>,
    focus: FocusHandle,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<ForwardClosed> for ForwardView {}

impl Focusable for ForwardView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ForwardView {
    pub fn new(session: Entity<Session>, channel: Id, message: Id, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let comment = cx.new(|cx| InputState::new(window, cx).placeholder("Add an optional message…"));
        let subs = vec![
            cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    this.refresh(cx);
                }
            }),
            cx.subscribe_in(&comment, window, |this, _, ev: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.send(cx);
                }
            }),
        ];
        let preview = {
            let s = session.read(cx).store();
            s.messages
                .get(&channel)
                .and_then(|w| w.messages.iter().find(|m| m.id == message))
                .map(|m| {
                    let t: String = m.content.split_whitespace().collect::<Vec<_>>().join(" ");
                    if t.is_empty() && !m.attachments.is_empty() {
                        format!("{} attachment(s)", m.attachments.len())
                    } else {
                        t.chars().take(140).collect()
                    }
                })
                .unwrap_or_default()
        };
        search.update(cx, |s, cx| s.focus(window, cx));
        let mut this = ForwardView { session, channel, message, preview, search, comment, dests: vec![], picked: vec![], sending: false, error: None, focus: cx.focus_handle(), _subs: subs };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).value().trim().to_lowercase();
        let session = self.session.read(cx);
        let s = session.store();
        let me = s.me.id;
        let mut scored: Vec<(i32, usize, Dest)> = vec![];
        let mut push = |name: &str, order: usize, d: Dest| {
            let sc = if q.is_empty() { Some(0) } else { crate::fmt::fuzzy(&q, &name.to_lowercase()) };
            if let Some(sc) = sc {
                scored.push((sc, order, d));
            }
        };
        let mut order = 0;
        for c in s.private_channels_sorted() {
            let name = s.channel_name(c);
            let group = s.channels.get(&c).is_some_and(|x| x.kind == ChannelKind::GroupDm);
            order += 1;
            push(&name, order, Dest { channel: c, label: name.clone(), sub: None, icon: if group { icons::USERS } else { icons::AT } });
        }
        for (g, guild) in &s.guilds {
            for c in s.guild_channels.get(g).into_iter().flatten() {
                let Some(ch) = s.channels.get(c) else { continue };
                let postable = matches!(ch.kind, ChannelKind::Text | ChannelKind::Announcement | ChannelKind::Voice) || ch.kind.is_thread() && !ch.thread_metadata.as_ref().is_some_and(|t| t.archived || t.locked);
                if !postable {
                    continue;
                }
                let need = if ch.kind.is_thread() { perms::SEND_MESSAGES_IN_THREADS } else { perms::SEND_MESSAGES };
                let have = corvid_discord::perms::channel_permissions(&s, me, *c);
                if have & perms::VIEW_CHANNEL == 0 || have & need == 0 {
                    continue;
                }
                let name = s.channel_name(*c);
                order += 1;
                push(&name, order + 100_000, Dest { channel: *c, label: name.clone(), sub: Some(guild.name.clone()), icon: channel_icon(ch.kind) });
            }
        }
        drop(s);
        scored.sort_by_key(|(sc, o, _)| (std::cmp::Reverse(*sc), *o));
        scored.truncate(40);
        // Keep picked destinations visible even when filtered out.
        let mut dests: Vec<Dest> = scored.into_iter().map(|(_, _, d)| d).collect();
        for p in &self.picked {
            if !dests.iter().any(|d| d.channel == *p)
                && let Some(d) = self.dests.iter().find(|d| d.channel == *p)
            {
                dests.insert(0, d.clone());
            }
        }
        self.dests = dests;
        cx.notify();
    }

    fn toggle(&mut self, c: Id, cx: &mut Context<Self>) {
        if let Some(i) = self.picked.iter().position(|x| *x == c) {
            self.picked.remove(i);
        } else if self.picked.len() < MAX_TARGETS {
            self.picked.push(c);
        }
        cx.notify();
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        if self.picked.is_empty() || self.sending {
            return;
        }
        let backend = self.session.read(cx).backend.clone();
        let comment = Some(self.comment.read(cx).value().to_string()).filter(|c| !c.trim().is_empty());
        let (channel, message, targets) = (self.channel, self.message, self.picked.clone());
        self.sending = true;
        self.error = None;
        let this = cx.entity().downgrade();
        backend.forward(
            cx,
            targets,
            channel,
            message,
            comment,
            Box::new(move |res, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.sending = false;
                    match res {
                        Err(e) => {
                            this.error = Some(e);
                            cx.notify();
                        }
                        Ok(()) => cx.emit(ForwardClosed),
                    }
                });
            }),
        );
        cx.notify();
    }
}

impl Render for ForwardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let mut list = div().flex().flex_col().gap(px(2.));
        for d in &self.dests {
            let c = d.channel;
            let on = self.picked.contains(&c);
            let full = !on && self.picked.len() >= MAX_TARGETS;
            list = list.child(
                div()
                    .id(("fwd", c.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .h(px(40.))
                    .px(px(10.))
                    .rounded(px(4.))
                    .when(!full, |d| d.cursor_pointer().hover(|s| s.bg(p.hover)))
                    .when(full, |d| d.opacity(0.5))
                    .child(icons::icon(d.icon, 18., p.text_muted))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_color(p.text).child(SharedString::from(d.label.clone())))
                            .when_some(d.sub.clone(), |el, s| el.child(div().truncate().text_size(px(11.)).text_color(p.text_faint).child(SharedString::from(s)))),
                    )
                    .child(
                        div()
                            .size(px(20.))
                            .flex_none()
                            .rounded(px(4.))
                            .border_2()
                            .border_color(if on { p.accent } else { p.text_faint })
                            .when(on, |d| d.bg(p.accent))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(on, |d| d.child(icons::icon(icons::CHECK, 14., p.accent_fg))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(c, cx))),
            );
        }
        if self.dests.is_empty() {
            list = list.child(div().py(px(20.)).flex().justify_center().text_color(p.text_muted).child("No matches"));
        }
        let can_send = !self.picked.is_empty() && !self.sending;
        let send_label: SharedString = if self.sending {
            "Sending…".into()
        } else if self.picked.len() > 1 {
            format!("Send ({})", self.picked.len()).into()
        } else {
            "Send".into()
        };
        div()
            .track_focus(&self.focus)
            .key_context("Overlay")
            .on_action(cx.listener(|_, _: &CloseOverlay, _, cx| cx.emit(ForwardClosed)))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.stop_propagation();
                cx.emit(ForwardClosed)
            }))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(ForwardClosed)))
            .w(px(480.))
            .max_h(px(640.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .rounded(px(8.))
            .bg(p.chat)
            .border_1()
            .border_color(p.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(div().flex_1().text_size(px(18.)).font_weight(FontWeight::BOLD).text_color(p.header).child("Forward To"))
                    .child(div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(format!("{}/{MAX_TARGETS}", self.picked.len())))),
            )
            .child(Input::new(&self.search))
            .child(div().id("fwd-list").flex_1().min_h(px(120.)).max_h(px(360.)).overflow_y_scroll().child(list))
            .when(!self.preview.is_empty(), |d| {
                d.child(div().px(px(10.)).py(px(6.)).rounded(px(4.)).bg(p.panel).border_l_2().border_color(p.text_faint).text_size(px(13.)).text_color(p.text_muted).truncate().child(SharedString::from(self.preview.clone())))
            })
            .child(Input::new(&self.comment))
            .when_some(self.error.clone(), |d, e| d.child(div().text_size(px(12.)).text_color(p.danger).child(SharedString::from(format!("Couldn't forward: {e}")))))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.))
                    .child(div().id("fwd-cancel").px(px(16.)).py(px(8.)).rounded(px(4.)).cursor_pointer().text_color(p.text).hover(|s| s.underline()).child("Cancel").on_click(cx.listener(|_, _, _, cx| cx.emit(ForwardClosed))))
                    .child(
                        div()
                            .id("fwd-send")
                            .px(px(16.))
                            .py(px(8.))
                            .rounded(px(4.))
                            .bg(if can_send { p.accent } else { p.input })
                            .text_color(if can_send { p.accent_fg } else { p.text_faint })
                            .font_weight(FontWeight::MEDIUM)
                            .when(can_send, |d| d.cursor_pointer().hover(|s| s.opacity(0.9)))
                            .child(send_label)
                            .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
                    ),
            )
    }
}
