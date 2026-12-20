//! Main layout (rail | sidebar | chat or friends) plus window-level overlays
//! (quick switcher, settings, image viewer, link confirmation) and global
//! keyboard actions.
// SPDX-License-Identifier: MIT

use crate::app::AppConfig;
use crate::icons;
use crate::session::{Changes, Session, UiRequest};
use crate::settings::UiSettings;
use crate::theme::pal;
use crate::ui::actions::*;
use crate::ui::call::CallView;
use crate::ui::chat::ChatView;
use crate::ui::home::HomeView;
use crate::ui::login::AuthEvent;
use crate::ui::rail::GuildRail;
use crate::ui::settings_view::{SettingsEvent, SettingsView};
use crate::ui::sidebar::Sidebar;
use crate::ui::switcher::{QuickSwitcher as SwitcherView, SwitcherClosed};
use crate::ui::widgets::{avatar, icon_button};
use corvid_discord::model::{ChannelKind, Id};
use corvid_discord::Token;
use gpui::{div, img, prelude::*, pulsating_between, px, Animation, AnimationExt as _, AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, ObjectFit, ScrollDelta, SharedString, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::notification::Notification;
use gpui_component::WindowExt;
use std::rc::Rc;

struct Lightbox {
    url: String,
    original: String,
    width: u32,
    height: u32,
    zoom: f32,
    focus: FocusHandle,
}

enum Overlay {
    None,
    Switcher(Entity<SwitcherView>, gpui::Subscription),
    Settings(Entity<SettingsView>, gpui::Subscription),
    Lightbox(Lightbox),
    ConfirmUrl(String, FocusHandle),
    Forward(Entity<crate::ui::forward::ForwardView>, gpui::Subscription),
    Profile(Entity<crate::ui::profile::ProfileView>, gpui::Subscription),
}

pub struct MainView {
    session: Entity<Session>,
    cfg: Rc<AppConfig>,
    token: Option<Token>,
    rail: Entity<GuildRail>,
    sidebar: Entity<Sidebar>,
    chat: Entity<ChatView>,
    forum: Entity<crate::ui::forum::ForumView>,
    home: Entity<HomeView>,
    call: Entity<CallView>,
    overlay: Overlay,
    /// The debug sandbox's panel (F12), sandbox mode only.
    debug: Option<(Entity<crate::ui::debug_panel::DebugPanel>, gpui::Subscription)>,
    title: String,
    first_frame: bool,
    focus: FocusHandle,
    /// Painted bounds of popup buttons (tests click them).
    probes: Rc<std::cell::RefCell<std::collections::HashMap<&'static str, gpui::Bounds<gpui::Pixels>>>>,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<AuthEvent> for MainView {}

impl Focusable for MainView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MainView {
    #[cfg(test)]
    pub fn chat_composer_editing(&self, cx: &gpui::App) -> Option<Id> {
        self.chat.read(cx).composer.read(cx).editing()
    }

    #[cfg(test)]
    pub fn chat(&self) -> Entity<ChatView> {
        self.chat.clone()
    }

    #[cfg(test)]
    pub fn settings_view(&self) -> Option<Entity<SettingsView>> {
        match &self.overlay {
            Overlay::Settings(v, _) => Some(v.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn overlay_name(&self) -> &'static str {
        match self.overlay {
            Overlay::None => "none",
            Overlay::Switcher(..) => "switcher",
            Overlay::Settings(..) => "settings",
            Overlay::Lightbox(_) => "lightbox",
            Overlay::ConfirmUrl(..) => "confirm",
            Overlay::Forward(..) => "forward",
            Overlay::Profile(..) => "profile",
        }
    }

    pub fn new(session: Entity<Session>, cfg: Rc<AppConfig>, token: Option<Token>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rail = cx.new(|cx| GuildRail::new(session.clone(), cx));
        let sidebar = cx.new(|cx| Sidebar::new(session.clone(), cx));
        let chat = cx.new(|cx| ChatView::new(session.clone(), window, cx));
        let forum = cx.new(|cx| crate::ui::forum::ForumView::new(session.clone(), cx));
        let home = cx.new(|cx| HomeView::new(session.clone(), cx));
        let call = cx.new(|cx| CallView::new(session.clone(), cx));
        let subs = vec![
            cx.subscribe_in(&session, window, |this, _, ch: &Changes, window, cx| {
                for e in &ch.errors {
                    window.push_notification(Notification::error(e.clone()), cx);
                }
                if ch.nav || ch.all || ch.channels || ch.calls {
                    cx.notify();
                }
                let _ = this;
            }),
            cx.subscribe_in(&session, window, |this, _, req: &UiRequest, window, cx| this.request(req.clone(), window, cx)),
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                this.session.update(cx, |s, cx| {
                    s.window_active = active;
                    cx.emit(Changes { read_state: true, ..Default::default() });
                });
            }),
        ];
        session.update(cx, |s, _| s.window_active = window.is_window_active());
        MainView { session, cfg, token, rail, sidebar, chat, forum, home, call, overlay: Overlay::None, debug: None, title: String::new(), first_frame: true, focus: cx.focus_handle(), probes: Rc::default(), _subs: subs }
    }

    fn request(&mut self, req: UiRequest, window: &mut Window, cx: &mut Context<Self>) {
        match req {
            UiRequest::OpenSettings => self.open_settings(window, cx),
            UiRequest::QuickSwitcher => self.open_switcher(window, cx),
            UiRequest::Profile { user, guild } => self.open_profile(user, guild, window, cx),
            UiRequest::Forward { channel, message } => {
                let v = cx.new(|cx| crate::ui::forward::ForwardView::new(self.session.clone(), channel, message, window, cx));
                let sub = cx.subscribe_in(&v, window, |this, _, _: &crate::ui::forward::ForwardClosed, window, cx| this.close_overlay(window, cx));
                self.overlay = Overlay::Forward(v, sub);
                cx.notify();
            }
            UiRequest::Lightbox { url, original, width, height } => {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                self.overlay = Overlay::Lightbox(Lightbox { url, original, width, height, zoom: 1.0, focus });
                cx.notify();
            }
            UiRequest::ConfirmUrl(url) => {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                self.overlay = Overlay::ConfirmUrl(url, focus);
                cx.notify();
            }
        }
    }

    fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = Overlay::None;
        self.chat.update(cx, |c, cx| c.focus_composer(window, cx));
        cx.notify();
    }

    fn open_profile(&mut self, user: Id, guild: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        let v = cx.new(|cx| crate::ui::profile::ProfileView::new(self.session.clone(), user, guild, window, cx));
        let sub = cx.subscribe_in(&v, window, move |this, _, ev: &crate::ui::profile::ProfileEvent, window, cx| match ev {
            crate::ui::profile::ProfileEvent::Close => this.close_overlay(window, cx),
            crate::ui::profile::ProfileEvent::Open(u) => this.open_profile(*u, guild, window, cx),
        });
        self.overlay = Overlay::Profile(v, sub);
        cx.notify();
    }

    fn open_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Overlay::Switcher(..)) {
            self.close_overlay(window, cx);
            return;
        }
        let sw = cx.new(|cx| SwitcherView::new(self.session.clone(), window, cx));
        let sub = cx.subscribe_in(&sw, window, |this, _, _: &SwitcherClosed, window, cx| this.close_overlay(window, cx));
        self.overlay = Overlay::Switcher(sw, sub);
        cx.notify();
    }

    /// F12: the debug sandbox's panel (sandbox mode only).
    pub fn toggle_debug_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.session.read(cx).backend.is_demo() {
            return;
        }
        if self.debug.take().is_none() {
            let v = cx.new(|cx| crate::ui::debug_panel::DebugPanel::new(self.session.clone(), window, cx));
            let input = v.read(cx).command_input();
            input.update(cx, |s, cx| s.focus(window, cx));
            let sub = cx.subscribe_in(&v, window, |this, _, _: &crate::ui::debug_panel::DebugPanelClosed, window, cx| {
                this.debug = None;
                this.chat.update(cx, |c, cx| c.focus_composer(window, cx));
                cx.notify();
            });
            self.debug = Some((v, sub));
        } else {
            self.chat.update(cx, |c, cx| c.focus_composer(window, cx));
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn debug_panel_open(&self) -> bool {
        self.debug.is_some()
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Overlay::Settings(..)) {
            return;
        }
        let simulate = !self.cfg.backend_ready || self.cfg.demo;
        let view = cx.new(|cx| SettingsView::new(self.session.clone(), self.token.clone(), simulate, cx));
        view.read(cx).focus_handle(cx).focus(window, cx);
        let sub = cx.subscribe_in(&view, window, |this, _, ev: &SettingsEvent, window, cx| match ev {
            SettingsEvent::Close => this.close_overlay(window, cx),
            SettingsEvent::LogOut => {
                this.overlay = Overlay::None;
                let backend = this.session.read(cx).backend.clone();
                this.session.update(cx, |s, cx| s.leave_voice(cx));
                if !backend.is_demo() {
                    backend.logout(cx);
                }
                this.token = None;
                cx.emit(AuthEvent::LoggedOut);
            }
        });
        self.overlay = Overlay::Settings(view, sub);
        cx.notify();
    }

    fn step_channel(&mut self, delta: i32, unread_only: bool, cx: &mut Context<Self>) {
        let (order, cur) = {
            let s = self.session.read(cx);
            let st = s.store();
            let order: Vec<Id> = s.channel_order().into_iter().filter(|c| !unread_only || st.is_unread(*c) && !st.is_channel_muted(*c) || Some(*c) == s.nav.channel).collect();
            (order, s.nav.channel)
        };
        if order.is_empty() {
            return;
        }
        let ix = cur.and_then(|c| order.iter().position(|x| *x == c));
        let next = match ix {
            Some(i) => (i as i32 + delta).rem_euclid(order.len() as i32) as usize,
            None => 0,
        };
        let target = order[next];
        if Some(target) != cur {
            self.session.update(cx, |s, cx| s.select_channel(target, cx));
        }
    }

    fn update_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = {
            let s = self.session.read(cx);
            let st = s.store();
            let demo = if s.backend.is_demo() { " (sandbox)" } else { "" };
            match (s.nav.guild, s.nav.channel) {
                (Some(g), Some(c)) => format!("#{} | {} — corvid{demo}", st.channel_name(c), st.guilds.get(&g).map(|g| g.name.as_str()).unwrap_or("")),
                (None, Some(c)) => format!("@{} — corvid{demo}", st.channel_name(c)),
                _ => format!("Friends — corvid{demo}"),
            }
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
    }

    fn lightbox(&self, lb: &Lightbox, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let vp = cx.global::<UiSettings>().font_size;
        let _ = vp;
        let images = self.session.read(cx).images.read(cx);
        let loaded = images.get(&lb.url);
        let (w, h) = (lb.width as f32, lb.height as f32);
        let (fw, fh) = crate::images::fit(lb.width, lb.height, 1100., 720.);
        let (dw, dh) = (fw * lb.zoom, fh * lb.zoom);
        let original = lb.original.clone();
        let original2 = lb.original.clone();
        div()
            .track_focus(&lb.focus)
            .key_context("Overlay")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.85))
            .occlude()
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| this.close_overlay(window, cx)))
            .child(
                div()
                    .id("lightbox-scroll")
                    .flex_1()
                    .w_full()
                    .overflow_scroll()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_scroll(cx.listener(|this, ev: &gpui::ScrollEvent, _, cx| {
                        if !ev.modifiers.control {
                            return;
                        }
                        if let Overlay::Lightbox(lb) = &mut this.overlay {
                            let dy = match ev.delta {
                                ScrollDelta::Pixels(p) => f32::from(p.y) / 120.,
                                ScrollDelta::Lines(l) => l.y,
                            };
                            lb.zoom = (lb.zoom * (1. + dy * 0.15)).clamp(0.2, 8.);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(|this, _, window, cx| this.close_overlay(window, cx)))
                    .child(match loaded {
                        Some(l) => div().id("lightbox-img").w(px(dw)).h(px(dh)).flex_none().child(img(images.frame(&l, true)).size_full().object_fit(ObjectFit::Contain)).on_click(|_, _, cx| cx.stop_propagation()).into_any_element(),
                        None => div().text_color(gpui::white()).child("Loading…").into_any_element(),
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .p(px(10.))
                    .text_color(gpui::white())
                    .child(div().text_size(px(13.)).text_color(p.text_muted).child(SharedString::from(format!("{}×{} · {:.0}%", w as u32, h as u32, lb.zoom * 100.))))
                    .child(icon_button("zoom-out", icons::ZOOM_OUT, 18., gpui::white(), p.hover, "Zoom out (Ctrl+wheel)", cx.listener(|this, _, _, cx| {
                        if let Overlay::Lightbox(lb) = &mut this.overlay {
                            lb.zoom = (lb.zoom / 1.25).max(0.2);
                            cx.notify();
                        }
                    })))
                    .child(icon_button("zoom-reset", icons::ROTATE, 18., gpui::white(), p.hover, "Fit", cx.listener(|this, _, _, cx| {
                        if let Overlay::Lightbox(lb) = &mut this.overlay {
                            lb.zoom = 1.0;
                            cx.notify();
                        }
                    })))
                    .child(icon_button("zoom-in", icons::ZOOM_IN, 18., gpui::white(), p.hover, "Zoom in (Ctrl+wheel)", cx.listener(|this, _, _, cx| {
                        if let Overlay::Lightbox(lb) = &mut this.overlay {
                            lb.zoom = (lb.zoom * 1.25).min(8.);
                            cx.notify();
                        }
                    })))
                    .child(icon_button("lb-copy", icons::LINK, 18., gpui::white(), p.hover, "Copy link", move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(original.clone()))))
                    .child(icon_button("lb-open", icons::EXTERNAL, 18., gpui::white(), p.hover, "Open original in browser", move |_, _, cx| cx.open_url(&original2)))
                    .child(icon_button("lb-close", icons::X, 18., gpui::white(), p.hover, "Close (Esc)", cx.listener(|this, _, window, cx| this.close_overlay(window, cx)))),
            )
            .into_any_element()
    }


    /// The incoming call popup: caller (or group), Decline and Accept. Sits
    /// above everything, overlays included; only the card takes clicks.
    fn incoming_call(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = pal(cx);
        let session = self.session.read(cx);
        let ch = session.incoming_call()?;
        let caller = session.caller(ch);
        let s = session.store();
        let c = s.channels.get(&ch)?;
        let group = c.kind == ChannelKind::GroupDm;
        let who = caller.or_else(|| c.recipient_ids.first().copied());
        let who_name = who.map(|u| s.display_name(None, u)).unwrap_or_else(|| s.channel_name(ch));
        let (title, sub): (SharedString, SharedString) = if group {
            (s.channel_name(ch).into(), format!("{who_name} is calling…").into())
        } else {
            (who_name.into(), "Incoming call…".into())
        };
        let user = who.and_then(|u| s.users.get(&u).cloned()).unwrap_or_default();
        drop(s);
        let images = session.images.read(cx);
        let pic: AnyElement = if group {
            div().size(px(80.)).rounded_full().bg(p.accent).flex().items_center().justify_center().child(icons::icon(icons::USERS, 40., p.accent_fg)).into_any_element()
        } else {
            avatar(images, &p, &user, 80., None, p.rail, false)
        };
        let ring = div()
            .rounded_full()
            .border_4()
            .border_color(p.success)
            .child(pic)
            .with_animation("incoming-ring", Animation::new(std::time::Duration::from_millis(1400)).repeat().with_easing(pulsating_between(0.4, 1.0)), |d, t| d.opacity(t));
        let probes = self.probes.clone();
        let button = |id: &'static str, icon: &'static str, bg: gpui::Hsla, tip: &'static str| {
            let probes = probes.clone();
            div()
                .id(id)
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(52.))
                .rounded_full()
                .bg(bg)
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .child(icons::icon(icon, 24., gpui::white()))
                .child(gpui::canvas(move |b, _, _| probes.borrow_mut().insert(id, b), |_, _, _, _| {}).absolute().size_full())
                .tooltip(crate::ui::widgets::tooltip(tip))
        };
        let w1 = self.session.downgrade();
        let w2 = self.session.downgrade();
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(72.))
                .child(
                    div()
                        .id("incoming-call")
                        .occlude()
                        .w(px(280.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(10.))
                        .p(px(22.))
                        .rounded(px(12.))
                        .bg(p.rail)
                        .border_1()
                        .border_color(p.border)
                        .shadow_lg()
                        .child(ring)
                        .child(div().pt(px(4.)).max_w_full().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(18.)).font_weight(FontWeight::BOLD).text_color(p.header).child(title))
                        .child(div().text_size(px(13.)).text_color(p.text_muted).child(sub))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(40.))
                                .pt(px(10.))
                                .child(button("incoming-decline", icons::PHONE_OFF, p.danger, "Decline").on_click(move |_, _, cx| {
                                    if let Some(s) = w1.upgrade() {
                                        s.update(cx, |s, cx| s.decline_call(ch, cx));
                                    }
                                }))
                                .child(button("incoming-accept", icons::PHONE, p.success, "Accept").on_click(move |_, _, cx| {
                                    if let Some(s) = w2.upgrade() {
                                        s.update(cx, |s, cx| s.accept_call(ch, cx));
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Test hook: where a popup button was last painted.
    #[cfg(test)]
    pub fn probe(&self, id: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.probes.borrow().get(id).copied()
    }

    fn confirm_url(&self, url: &str, focus: &FocusHandle, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let u = url.to_owned();
        div()
            .track_focus(focus)
            .key_context("Overlay")
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| this.close_overlay(window, cx)))
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.7))
            .occlude()
            .child(
                div()
                    .w(px(460.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(20.))
                    .rounded(px(8.))
                    .bg(p.sidebar)
                    .shadow_lg()
                    .child(div().text_size(px(20.)).font_weight(FontWeight::BOLD).child("Leaving corvid"))
                    .child(div().text_color(p.text_muted).child("This link's text doesn't match where it goes. It goes to:"))
                    .child(div().p(px(10.)).rounded(px(4.)).bg(p.rail).text_size(px(14.)).text_color(p.link).child(SharedString::from(url.to_owned())))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(Button::new("url-cancel").label("Go Back").on_click(cx.listener(|this, _, window, cx| this.close_overlay(window, cx))))
                            .child(Button::new("url-visit").primary().label("Visit Site").on_click(cx.listener(move |this, _, window, cx| {
                                cx.open_url(&u);
                                this.close_overlay(window, cx);
                            }))),
                    ),
            )
            .into_any_element()
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        if self.first_frame {
            self.first_frame = false;
            if let Some(t) = crate::STARTED.get() {
                log::info!("first main frame after {:.0} ms", t.elapsed().as_secs_f64() * 1000.);
            }
            if std::env::var_os("CORVID_NATIVE_EXIT_AFTER_FIRST_FRAME").is_some() {
                cx.defer(|cx| {
                    if let Some(t) = crate::STARTED.get() {
                        eprintln!("startup-to-first-frame-ms {:.1}", t.elapsed().as_secs_f64() * 1000.);
                    }
                    cx.quit();
                });
            }
        }
        self.update_title(window, cx);
        // Probes are re-recorded by this frame's prepaint.
        self.probes.borrow_mut().clear();
        let home = self.session.read(cx).nav.guild.is_none() && self.session.read(cx).nav.channel.is_none();
        let in_call = self.session.read(cx).call.open && self.session.read(cx).voice.channel.is_some();
        let forum_ch = {
            let s = self.session.read(cx);
            s.nav.channel.filter(|c| s.store().channels.get(c).is_some_and(|c| matches!(c.kind, corvid_discord::model::ChannelKind::Forum | corvid_discord::model::ChannelKind::Media)))
        };
        let center: AnyElement = if in_call {
            self.call.clone().into_any_element()
        } else if home {
            self.home.clone().into_any_element()
        } else if let Some(f) = forum_ch {
            if self.forum.read(cx).channel() != Some(f) {
                self.forum.update(cx, |v, cx| v.set_channel(f, cx));
            }
            self.forum.clone().into_any_element()
        } else {
            self.chat.clone().into_any_element()
        };
        let overlay: Option<AnyElement> = match &self.overlay {
            Overlay::None => None,
            Overlay::Switcher(sw, _) => Some(div().absolute().inset_0().bg(gpui::black().opacity(0.6)).flex().justify_center().pt(px(120.)).child(sw.clone()).into_any_element()),
            Overlay::Settings(v, _) => Some(v.clone().into_any_element()),
            Overlay::Lightbox(lb) => Some(self.lightbox(lb, cx)),
            Overlay::ConfirmUrl(u, f) => Some(self.confirm_url(&u.clone(), &f.clone(), cx)),
            Overlay::Profile(v, _) => Some(div().absolute().inset_0().bg(gpui::black().opacity(0.6)).flex().justify_center().items_center().child(v.clone()).into_any_element()),
            Overlay::Forward(v, _) => Some(div().absolute().inset_0().bg(gpui::black().opacity(0.6)).flex().justify_center().items_center().child(v.clone()).into_any_element()),
        };
        let ptt = cx.global::<UiSettings>().voice.push_to_talk.then(|| cx.global::<UiSettings>().voice.ptt_key.clone()).map(|k| k.rsplit('-').next().unwrap_or("").to_owned()).filter(|k| !k.is_empty());
        let ptt2 = ptt.clone();
        let session_k = self.session.clone();
        let session_k2 = self.session.clone();
        let incoming = self.incoming_call(cx);
        div()
            .id("main")
            .track_focus(&self.focus)
            .key_context("Corvid")
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .bg(p.chat)
            .text_color(p.text)
            .on_action(cx.listener(|this, _: &QuickSwitcher, window, cx| this.open_switcher(window, cx)))
            .on_action(cx.listener(|this, _: &PrevChannel, _, cx| this.step_channel(-1, false, cx)))
            .on_action(cx.listener(|this, _: &NextChannel, _, cx| this.step_channel(1, false, cx)))
            .on_action(cx.listener(|this, _: &PrevUnread, _, cx| this.step_channel(-1, true, cx)))
            .on_action(cx.listener(|this, _: &NextUnread, _, cx| this.step_channel(1, true, cx)))
            .on_action(cx.listener(|this, _: &ToggleMute, _, cx| this.session.update(cx, |s, cx| s.toggle_mute(cx))))
            .on_action(cx.listener(|this, _: &ToggleDeafen, _, cx| this.session.update(cx, |s, cx| s.toggle_deaf(cx))))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)))
            .on_action(cx.listener(|this, _: &ChatPageUp, _, cx| this.chat.update(cx, |c, cx| {
                c.page(true);
                cx.notify();
            })))
            .on_action(cx.listener(|this, _: &ChatPageDown, _, cx| this.chat.update(cx, |c, cx| {
                c.page(false);
                cx.notify();
            })))
            .on_action(cx.listener(|this, _: &MarkRead, _, cx| {
                let (b, c) = {
                    let s = this.session.read(cx);
                    (s.backend.clone(), s.nav.channel)
                };
                if let Some(c) = c {
                    b.ack(cx, c);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleMemberList, _, cx| this.chat.update(cx, |c, cx| c.toggle_members(cx))))
            .on_action(cx.listener(|this, _: &JumpToPresent, _, cx| this.chat.update(cx, |c, cx| c.jump_to_present(cx))))
            .on_action(cx.listener(|this, _: &FocusComposer, window, cx| this.chat.update(cx, |c, cx| c.focus_composer(window, cx))))
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                if !this.chat.update(cx, |c, cx| c.copy_selection(cx)) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleDebugPanel, window, cx| this.toggle_debug_panel(window, cx)))
            .on_action(|_: &Quit, _, cx| cx.quit())
            .when_some(ptt, |d, k| {
                d.on_key_down(move |ev, _, cx| {
                    if ev.keystroke.key == k && !ev.is_held {
                        session_k.read(cx).set_ptt(true);
                    }
                })
            })
            .when_some(ptt2, |d, k| {
                d.on_key_up(move |ev, _, cx| {
                    if ev.keystroke.key == k {
                        session_k2.read(cx).set_ptt(false);
                    }
                })
            })
            .child(self.rail.clone())
            .child(self.sidebar.clone())
            .child(center)
            .when_some(self.debug.as_ref().map(|(v, _)| v.clone()), |d, v| d.child(div().absolute().top_0().right_0().h_full().child(v)))
            .children(overlay)
            .children(incoming)
    }
}
