//! User settings overlay: account (log out, token storage), appearance,
//! notifications, voice & audio, privacy, advanced.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::Session;
use crate::settings::UiSettings;
use crate::theme::pal;
use crate::ui::actions::CloseOverlay;
use crate::ui::storage::{StorageEvent, StoragePicker};
use crate::ui::widgets::{avatar, icon_button};
use corvid_discord::Token;
use gpui::{div, prelude::*, px, AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::switch::Switch;

#[path = "voice_test.rs"]
mod voice_test;

pub enum SettingsEvent {
    Close,
    LogOut,
}

#[derive(Clone, Copy, PartialEq)]
enum Section {
    Account,
    Appearance,
    Notifications,
    Voice,
    Privacy,
    Advanced,
}

pub struct SettingsView {
    session: Entity<Session>,
    section: Section,
    focus: FocusHandle,
    token: Option<Token>,
    simulate_auth: bool,
    storage: Option<(Entity<StoragePicker>, gpui::Subscription)>,
    confirm_logout: bool,
    devices: Option<Result<(Vec<corvid_voice::AudioDevice>, Vec<corvid_voice::AudioDevice>), String>>,
    storage_note: Option<SharedString>,
    voice_test: voice_test::VoiceTest,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Call something that may still be a `todo!()` in a sibling crate without
/// taking the UI down. The default panic hook is silenced for the call.
pub fn guarded<R>(f: impl FnOnce() -> R + std::panic::UnwindSafe) -> Result<R, String> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let r = std::panic::catch_unwind(f);
    std::panic::set_hook(hook);
    r.map_err(|e| e.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| e.downcast_ref::<String>().cloned()).unwrap_or_else(|| "not implemented".into()))
}

impl SettingsView {
    pub fn new(session: Entity<Session>, token: Option<Token>, simulate_auth: bool, cx: &mut Context<Self>) -> Self {
        SettingsView { session, section: Section::Account, focus: cx.focus_handle(), token, simulate_auth, storage: None, confirm_logout: false, devices: None, storage_note: None, voice_test: Default::default() }
    }

    fn save(cx: &mut App, dir: &std::path::Path, f: impl FnOnce(&mut UiSettings)) {
        let s = cx.global_mut::<UiSettings>();
        f(s);
        s.save(dir);
        cx.refresh_windows();
    }

    fn switch(&self, id: &'static str, label: &'static str, desc: Option<&'static str>, value: bool, set: fn(&mut UiSettings, bool), cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let dir = self.session.read(cx).backend.data_dir.clone();
        let session = self.session.clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(16.))
            .py(px(12.))
            .border_b_1()
            .border_color(p.divider)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .child(div().font_weight(FontWeight::MEDIUM).child(label))
                    .when_some(desc, |d, t| d.child(div().text_size(px(13.)).text_color(p.text_muted).child(t))),
            )
            .child(Switch::new(id).checked(value).on_click(move |v, _, cx| {
                let v = *v;
                Self::save(cx, &dir, |s| set(s, v));
                // Voice settings feed a live connection.
                session.read(cx).apply_voice_config(cx);
            }))
            .into_any_element()
    }

    fn stepper(&self, id: &'static str, label: &'static str, value: String, dec: fn(&mut UiSettings), inc: fn(&mut UiSettings), cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let dir = self.session.read(cx).backend.data_dir.clone();
        let dir2 = dir.clone();
        let session = self.session.clone();
        let session2 = self.session.clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .py(px(12.))
            .border_b_1()
            .border_color(p.divider)
            .child(div().flex_1().font_weight(FontWeight::MEDIUM).child(label))
            .child(Button::new((id, 0usize)).ghost().compact().label("−").on_click(move |_, _, cx| {
                Self::save(cx, &dir, dec);
                session.read(cx).apply_voice_config(cx);
            }))
            .child(div().w(px(72.)).flex().justify_center().text_color(p.text).child(SharedString::from(value)))
            .child(Button::new((id, 1usize)).ghost().compact().label("+").on_click(move |_, _, cx| {
                Self::save(cx, &dir2, inc);
                session2.read(cx).apply_voice_config(cx);
            }))
            .into_any_element()
    }

    fn heading(t: &'static str, cx: &App) -> AnyElement {
        let p = pal(cx);
        div().text_size(px(20.)).font_weight(FontWeight::BOLD).text_color(p.header).pb(px(12.)).child(t).into_any_element()
    }

    fn open_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = match (&self.token, self.simulate_auth) {
            (Some(t), _) => t.clone(),
            (None, true) => Token::new("demo-token".into()),
            (None, false) => {
                self.storage_note = Some("No login in memory to re-store; log out and in again.".into());
                cx.notify();
                return;
            }
        };
        let dir = self.session.read(cx).backend.data_dir.clone();
        let picker = cx.new(|cx| StoragePicker::new(token, dir, true, self.simulate_auth, window, cx));
        let sub = cx.subscribe(&picker, |this, _, ev: &StorageEvent, cx| {
            this.storage = None;
            if let StorageEvent::Done(_) = ev {
                this.storage_note = Some("Login storage updated.".into());
            }
            cx.notify();
        });
        self.storage = Some((picker, sub));
        cx.notify();
    }

    fn account(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let s = session.store();
        let images = session.images.read(cx);
        let me = s.me.clone();
        let av = avatar(images, &p, &me, 80., None, p.panel, true);
        let demo = session.backend.is_demo();
        drop(s);
        let name: SharedString = me.display_name().to_owned().into();
        let uname: SharedString = me.username.clone().into();
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(Self::heading("My Account", cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(16.))
                    .p(px(16.))
                    .rounded(px(8.))
                    .bg(p.rail)
                    .child(av)
                    .child(div().flex().flex_col().child(div().text_size(px(20.)).font_weight(FontWeight::BOLD).child(name)).child(div().text_color(p.text_muted).child(uname)))
                    .when(demo, |d| d.child(div().ml_auto().px(px(8.)).py(px(2.)).rounded(px(4.)).bg(p.warning.opacity(0.2)).text_color(p.warning).text_size(px(12.)).child("DEMO ACCOUNT"))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Login storage"))
                    .child(div().text_size(px(13.)).text_color(p.text_muted).child("Your Discord token is kept in the system keyring (Secret Service) or encrypted with a passphrase — never in a plain file."))
                    .child(div().flex().flex_row().gap_2().child(Button::new("change-storage").label("Change where the login is stored…").on_click(cx.listener(|this, _, window, cx| this.open_storage(window, cx)))))
                    .when_some(self.storage_note.clone(), |d, n| d.child(div().text_size(px(13.)).text_color(p.success).child(n))),
            )
            .child(div().h(px(1.)).bg(p.divider))
            .child(if self.confirm_logout {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child("Log out and forget the stored login on this computer?"))
                    .child(Button::new("logout-cancel").label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_logout = false;
                        cx.notify();
                    })))
                    .child(Button::new("logout-ok").danger().label("Log Out").on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::LogOut))))
                    .into_any_element()
            } else {
                div()
                    .child(Button::new("logout").danger().icon(gpui_component::Icon::empty().path(icons::LOG_OUT)).label("Log Out").on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_logout = true;
                        cx.notify();
                    })))
                    .into_any_element()
            })
            .into_any_element()
    }

    fn appearance(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let st = cx.global::<UiSettings>().clone();
        let theme_path = crate::theme::theme_path(&self.session.read(cx).backend.data_dir);
        let tp: SharedString = theme_path.display().to_string().into();
        div()
            .flex()
            .flex_col()
            .child(Self::heading("Appearance", cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .pb(px(12.))
                    .border_b_1()
                    .border_color(p.divider)
                    .child(div().font_weight(FontWeight::MEDIUM).child("Theme"))
                    .child(div().text_size(px(13.)).text_color(p.text_muted).child("Colors come from this file (Catppuccin Mocha by default) and reload as soon as it is saved:"))
                    .child(div().text_size(px(13.)).font_family(gpui_component::ActiveTheme::theme(&**cx).mono_font_family.clone()).text_color(p.text).child(tp))
                    .child(div().child(Button::new("open-theme").label("Open theme file").on_click(move |_, _, cx| cx.open_url(&format!("file://{}", theme_path.display()))))),
            )
            .child(self.stepper("font", "Chat font size", format!("{} px", st.font_size), |s| s.font_size = (s.font_size - 1.).max(12.), |s| s.font_size = (s.font_size + 1.).min(22.), cx))
            .child(self.switch("compact", "Compact mode", Some("Less space between messages."), st.compact, |s, v| s.compact = v, cx))
            .child(self.switch("clock", "24-hour clock", None, st.clock_24h, |s, v| s.clock_24h = v, cx))
            .child(self.switch("anim", "Animate avatars on hover only", Some("Otherwise animated avatars play all the time."), st.animate_avatars_on_hover, |s, v| s.animate_avatars_on_hover = v, cx))
            .child(self.switch("members", "Show member list", None, st.show_member_list, |s, v| s.show_member_list = v, cx))
            .into_any_element()
    }

    fn notifications(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let st = cx.global::<UiSettings>().clone();
        div()
            .flex()
            .flex_col()
            .child(Self::heading("Notifications", cx))
            .child(self.switch("desk", "Desktop notifications", Some("Only while corvid isn't focused. Muted servers and channels stay quiet."), st.desktop_notifications, |s, v| s.desktop_notifications = v, cx))
            .child(self.switch("dms", "Direct messages", None, st.notify_dms, |s, v| s.notify_dms = v, cx))
            .child(self.switch("mentions", "Mentions and replies", None, st.notify_mentions, |s, v| s.notify_mentions = v, cx))
            .child(self.switch("ring", "Ring sound for incoming calls", Some("A chime on your output device while a DM call rings you."), st.ring_sound, |s, v| s.ring_sound = v, cx))
            .into_any_element()
    }

    fn voice(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let st = cx.global::<UiSettings>().clone();
        if self.devices.is_none() {
            self.devices = Some(guarded(corvid_voice::devices));
        }
        let dir = self.session.read(cx).backend.data_dir.clone();
        let device_picker = |id: &'static str, label: &'static str, list: Vec<corvid_voice::AudioDevice>, current: Option<String>, input: bool| {
            let dir = dir.clone();
            let cur_label: SharedString = current.clone().map(|c| list.iter().find(|d| d.name == c).map(|d| d.description.clone()).unwrap_or(c)).unwrap_or_else(|| "Default".into()).into();
            div()
                .flex()
                .flex_row()
                .items_center()
                .py(px(12.))
                .border_b_1()
                .border_color(p.divider)
                .child(div().flex_1().font_weight(FontWeight::MEDIUM).child(label))
                .child(Button::new(id).label(cur_label).dropdown_menu(move |menu, _, _| {
                    let mut m = menu;
                    let mut entries: Vec<(Option<String>, String)> = vec![(None, "Default".into())];
                    entries.extend(list.iter().map(|d| (Some(d.name.clone()), d.description.clone())));
                    for (name, desc) in entries {
                        let dir = dir.clone();
                        let checked = name == current;
                        m = m.item(PopupMenuItem::new(desc).checked(checked).on_click(move |_, _, cx| {
                            let name = name.clone();
                            Self::save(cx, &dir, |s| if input { s.voice.input_device = name } else { s.voice.output_device = name });
                        }));
                    }
                    m
                }))
        };
        let mut col = div().flex().flex_col().child(Self::heading("Voice & Audio", cx));
        match self.devices.clone() {
            Some(Ok((inputs, outputs))) => {
                col = col.child(device_picker("in-dev", "Input device", inputs, st.voice.input_device.clone(), true)).child(device_picker("out-dev", "Output device", outputs, st.voice.output_device.clone(), false));
            }
            Some(Err(e)) => {
                col = col.child(div().py(px(12.)).text_color(p.text_muted).child(SharedString::from(format!("Couldn't list audio devices: {e}"))));
            }
            None => {}
        }
        let test = self.voice_test_section(window, cx);
        col.child(test).child(self.stepper("in-gain", "Input volume", format!("{}%", (st.voice.input_gain * 100.).round()), |s| s.voice.input_gain = (s.voice.input_gain - 0.1).max(0.), |s| s.voice.input_gain = (s.voice.input_gain + 0.1).min(2.), cx))
            .child(self.stepper("out-vol", "Output volume", format!("{}%", (st.voice.output_volume * 100.).round()), |s| s.voice.output_volume = (s.voice.output_volume - 0.1).max(0.), |s| s.voice.output_volume = (s.voice.output_volume + 0.1).min(2.), cx))
            .child(self.stepper("vad", "Input sensitivity", format!("{} dB", st.voice.vad_threshold_db.round()), |s| s.voice.vad_threshold_db = (s.voice.vad_threshold_db - 5.).max(-100.), |s| s.voice.vad_threshold_db = (s.voice.vad_threshold_db + 5.).min(0.), cx))
            .child(self.switch("ptt", "Push to talk", Some("Hold the key below while corvid is focused (Wayland has no global hotkeys without a portal)."), st.voice.push_to_talk, |s, v| s.voice.push_to_talk = v, cx))
            .child(div().py(px(8.)).text_size(px(13.)).text_color(p.text_muted).child(SharedString::from(format!("Push-to-talk key: {}", st.voice.ptt_key))))
            .child(self.switch("ns", "Noise suppression", None, st.voice.noise_suppression, |s, v| s.voice.noise_suppression = v, cx))
            .child(self.switch("aec", "Echo cancellation", None, st.voice.echo_cancellation, |s, v| s.voice.echo_cancellation = v, cx))
            .into_any_element()
    }

    fn privacy(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let st = cx.global::<UiSettings>().clone();
        div()
            .flex()
            .flex_col()
            .child(Self::heading("Privacy", cx))
            .child(self.switch("silent", "Silent typing", Some("Don't tell others when you're typing."), st.silent_typing, |s, v| s.silent_typing = v, cx))
            .child(self.switch("logger", "Message logger", Some("Keep deleted messages (tinted red) and earlier versions of edited ones for this session. Applies after restart."), st.message_logger, |s, v| s.message_logger = v, cx))
            .into_any_element()
    }

    fn advanced(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let mem = self.session.read(cx).images.read(cx).memory_bytes();
        let md = self.session.read(cx).md.len();
        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(Self::heading("Advanced", cx))
            .child(div().text_color(p.text_muted).child("Everything here is drawn on the GPU (GPUI). Features without a native UI yet open the web view (the `corvid` CEF build) on the same page."))
            .child(div().child(Button::new("web").icon(gpui_component::Icon::empty().path(icons::EXTERNAL)).label("Open in web view").on_click(cx.listener(|this, _, _, cx| {
                this.session.update(cx, |s, cx| {
                    let (g, c) = (s.nav.guild, s.nav.channel);
                    s.open_in_web(g, c, cx)
                });
            }))))
            .child(div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(format!("Image cache in memory: {} · parsed messages cached: {md}", crate::fmt::human_size(mem as u64)))))
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let nav = |this: &Self, s: Section, label: &'static str, icon: &'static str, cx: &mut Context<Self>| {
            let selected = this.section == s;
            div()
                .id(label)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .h(px(34.))
                .px(px(10.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_color(if selected { p.text } else { p.text_muted })
                .when(selected, |d| d.bg(p.selected))
                .hover(|st| st.bg(p.hover))
                .child(icons::icon(icon, 16., if selected { p.text } else { p.text_muted }))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.section = s;
                    cx.notify();
                }))
        };
        let content = match self.section {
            Section::Account => self.account(cx),
            Section::Appearance => self.appearance(cx),
            Section::Notifications => self.notifications(cx),
            Section::Voice => self.voice(window, cx),
            Section::Privacy => self.privacy(cx),
            Section::Advanced => self.advanced(cx),
        };
        let storage = self.storage.as_ref().map(|(p, _)| p.clone());
        div()
            .track_focus(&self.focus)
            .key_context("Overlay")
            .on_action(cx.listener(|this, _: &CloseOverlay, _, cx| {
                if this.storage.take().is_some() {
                    cx.notify();
                } else {
                    cx.emit(SettingsEvent::Close);
                }
            }))
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .bg(p.chat)
            .occlude()
            .child(
                div()
                    .w(px(260.))
                    .h_full()
                    .flex()
                    .flex_col()
                    .items_end()
                    .bg(p.sidebar)
                    .pt(px(48.))
                    .pr(px(8.))
                    .child(
                        div()
                            .w(px(200.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().px(px(10.)).pb(px(6.)).text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(p.text_faint).child("USER SETTINGS"))
                            .child(nav(self, Section::Account, "My Account", icons::USER, cx))
                            .child(nav(self, Section::Privacy, "Privacy", icons::SHIELD, cx))
                            .child(div().px(px(10.)).pt(px(14.)).pb(px(6.)).text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(p.text_faint).child("APP SETTINGS"))
                            .child(nav(self, Section::Appearance, "Appearance", icons::MONITOR, cx))
                            .child(nav(self, Section::Notifications, "Notifications", icons::BELL, cx))
                            .child(nav(self, Section::Voice, "Voice & Audio", icons::MIC, cx))
                            .child(nav(self, Section::Advanced, "Advanced", icons::KEYBOARD, cx)),
                    ),
            )
            .child(div().id("settings-scroll").flex_1().h_full().overflow_y_scroll().child(div().max_w(px(740.)).px(px(40.)).pt(px(48.)).pb(px(80.)).child(content)))
            .child(div().pt(px(48.)).pr(px(24.)).child(icon_button("close-settings", icons::X, 20., p.text_muted, p.hover, "Close (Esc)", cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Close)))))
            .when_some(storage, |d, picker| d.child(div().absolute().inset_0().bg(gpui::black().opacity(0.6)).flex().items_center().justify_center().child(picker)))
    }
}
