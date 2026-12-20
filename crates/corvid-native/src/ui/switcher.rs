//! Ctrl+K quick switcher: fuzzy over channels, DMs and servers.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::Session;
use crate::theme::pal;
use crate::ui::actions::CloseOverlay;
use crate::ui::widgets::channel_icon;
use corvid_discord::model::{ChannelKind, Id};
use gpui::{div, prelude::*, px, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window};
use gpui_component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::Sizable;

pub struct SwitcherClosed;

#[derive(Clone)]
enum Target {
    Channel(Id),
    Guild(Id),
}

#[derive(Clone)]
struct Hit {
    label: String,
    sub: Option<String>,
    icon: &'static str,
    target: Target,
    unread: bool,
}

pub struct QuickSwitcher {
    session: Entity<Session>,
    input: Entity<InputState>,
    hits: Vec<Hit>,
    sel: usize,
    focus: FocusHandle,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<SwitcherClosed> for QuickSwitcher {}

impl Focusable for QuickSwitcher {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QuickSwitcher {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Where would you like to go?"));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => this.search(cx),
            InputEvent::PressEnter { .. } => this.go(this.sel, window, cx),
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        let mut this = QuickSwitcher { session, input, hits: vec![], sel: 0, focus: cx.focus_handle(), _subs: vec![sub] };
        this.search(cx);
        this
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let q = self.input.read(cx).value().trim().to_lowercase();
        let session = self.session.read(cx);
        let s = session.store();
        let mut scored: Vec<(i32, Hit)> = vec![];
        let mut push = |name: &str, hit: Hit| {
            let sc = if q.is_empty() { Some(0) } else { crate::fmt::fuzzy(&q, &name.to_lowercase()) };
            if let Some(sc) = sc {
                scored.push((sc + if hit.unread { 2 } else { 0 }, hit));
            }
        };
        for c in s.private_channels_sorted() {
            let name = s.channel_name(c);
            let group = s.channels.get(&c).is_some_and(|x| x.kind == ChannelKind::GroupDm);
            push(&name, Hit { label: name.clone(), sub: None, icon: if group { icons::USERS } else { icons::AT }, target: Target::Channel(c), unread: s.is_unread(c) });
        }
        for (g, guild) in &s.guilds {
            push(&guild.name, Hit { label: guild.name.clone(), sub: Some("Server".into()), icon: icons::HOUSE, target: Target::Guild(*g), unread: s.guild_unread(*g) });
            for c in s.guild_channels.get(g).into_iter().flatten() {
                let Some(ch) = s.channels.get(c) else { continue };
                if ch.kind == ChannelKind::Category || ch.kind.is_thread() && ch.thread_metadata.as_ref().is_some_and(|t| t.archived) {
                    continue;
                }
                let name = s.channel_name(*c);
                push(&name, Hit { label: name.clone(), sub: Some(guild.name.to_uppercase()), icon: channel_icon(ch.kind), target: Target::Channel(*c), unread: s.is_unread(*c) && !s.is_channel_muted(*c) });
            }
        }
        // Empty query: unread first, then recent DMs.
        drop(s);
        scored.sort_by_key(|(sc, h)| (std::cmp::Reverse(*sc), h.label.to_lowercase()));
        scored.truncate(if q.is_empty() { 8 } else { 12 });
        self.hits = scored.into_iter().map(|(_, h)| h).collect();
        self.sel = 0;
        cx.notify();
    }

    fn go(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get(ix).cloned() else { return };
        self.session.update(cx, |s, cx| match hit.target {
            Target::Channel(c) => s.select_channel(c, cx),
            Target::Guild(g) => s.select_guild(Some(g), cx),
        });
        cx.emit(SwitcherClosed);
    }
}

impl Render for QuickSwitcher {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let mut list = div().flex().flex_col().gap(px(2.));
        for (i, h) in self.hits.iter().enumerate() {
            let selected = i == self.sel;
            list = list.child(
                div()
                    .id(("qs", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .h(px(36.))
                    .px(px(10.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(p.selected))
                    .hover(|s| s.bg(p.hover))
                    .child(icons::icon(h.icon, 18., p.text_muted))
                    .child(div().when(h.unread, |d| d.font_weight(FontWeight::BOLD)).text_color(if h.unread { p.header } else { p.text }).child(SharedString::from(h.label.clone())))
                    .when_some(h.sub.clone(), |d, s| d.child(div().text_size(px(11.)).font_weight(FontWeight::BOLD).text_color(p.text_faint).child(SharedString::from(s))))
                    .on_click(cx.listener(move |this, _, window, cx| this.go(i, window, cx))),
            );
        }
        div()
            .track_focus(&self.focus)
            .key_context("Overlay")
            .on_action(cx.listener(|_, _: &CloseOverlay, _, cx| cx.emit(SwitcherClosed)))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.stop_propagation();
                cx.emit(SwitcherClosed)
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                cx.stop_propagation();
                if !this.hits.is_empty() {
                    this.sel = if this.sel == 0 { this.hits.len() - 1 } else { this.sel - 1 };
                    cx.notify();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                cx.stop_propagation();
                if !this.hits.is_empty() {
                    this.sel = (this.sel + 1) % this.hits.len();
                    cx.notify();
                }
            }))
            .w(px(560.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .rounded(px(8.))
            .bg(p.sidebar)
            .shadow_lg()
            .occlude()
            .child(Input::new(&self.input).large())
            .child(list)
            .child(div().text_size(px(12.)).text_color(p.text_faint).child("↑↓ to navigate · Enter to select · Esc to close"))
    }
}
