//! Login (QR or email+password → MFA), token storage choice, and the unlock
//! screen for a passphrase-encrypted token.
//!
//! Secrets: password, MFA code and passphrase fields are emptied (value and
//! undo history, then the input entity itself is replaced) right after use.
//! Their text is moved into `Zeroizing` buffers for the call and never
//! logged, put in titles or notifications.
// SPDX-License-Identifier: MIT

use crate::app::{client_config, AppConfig};
use crate::theme::pal;
use corvid_discord::auth::{self, LoginResult, QrEvent};
use corvid_discord::Token;
use gpui::{
    div, img, prelude::*, px, App, Context, Entity, EventEmitter, FontWeight, ObjectFit, RenderImage, SharedString, Task,
    Window,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use std::rc::Rc;
use std::sync::Arc;
use zeroize::Zeroizing;

pub enum AuthEvent {
    LoggedIn(Token),
    LoggedOut,
}

fn masked_input(placeholder: &'static str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(placeholder))
}

fn plain_input(placeholder: &'static str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
}

/// Take the secret out of a field: copy into a zeroizing buffer, wipe the
/// field's text + undo history. The caller then replaces the entity.
fn take_secret(input: &Entity<InputState>, window: &mut Window, cx: &mut App) -> Zeroizing<String> {
    let v = Zeroizing::new(input.read(cx).value().to_string());
    input.update(cx, |s, cx| s.set_value("", window, cx));
    v
}

/// Rough passphrase strength: "weak" / "okay" / "strong".
pub fn strength(p: &str) -> (&'static str, u8) {
    let len = p.chars().count();
    let classes = [p.chars().any(|c| c.is_lowercase()), p.chars().any(|c| c.is_uppercase()), p.chars().any(|c| c.is_ascii_digit()), p.chars().any(|c| !c.is_alphanumeric())]
        .iter()
        .filter(|b| **b)
        .count();
    let words = p.split_whitespace().count();
    let score = len + classes * 3 + if words >= 4 { 10 } else { 0 };
    match score {
        0..=13 => ("weak", 0),
        14..=21 => ("okay", 1),
        _ => ("strong", 2),
    }
}

fn qr_image(data: &str) -> Option<Arc<RenderImage>> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let w = code.width();
    let scale = 6u32;
    let quiet = 2usize;
    let side = (w + quiet * 2) as u32 * scale;
    let colors = code.to_colors();
    let img = image::ImageBuffer::from_fn(side, side, |x, y| {
        let mx = (x / scale) as isize - quiet as isize;
        let my = (y / scale) as isize - quiet as isize;
        let dark = mx >= 0 && my >= 0 && (mx as usize) < w && (my as usize) < w && colors[my as usize * w + mx as usize] == qrcode::Color::Dark;
        if dark { image::Rgba([0x11, 0x11, 0x1b, 255]) } else { image::Rgba([255, 255, 255, 255]) }
    });
    Some(Arc::new(RenderImage::new(smallvec::SmallVec::from_elem(image::Frame::new(img), 1))))
}

enum Qr {
    Waiting,
    Code(Arc<RenderImage>),
    Scanned { username: String, avatar: Option<String> },
    Failed(String),
}

enum Step {
    Form,
    Mfa { ticket: String, totp: bool, backup_allowed: bool, use_backup: bool },
    /// Token in hand; the storage picker is created at the next render.
    PendingStore(Token),
    Store(Entity<crate::ui::storage::StoragePicker>, gpui::Subscription),
}

pub struct LoginView {
    cfg: Rc<AppConfig>,
    step: Step,
    qr: Qr,
    email: Entity<InputState>,
    password: Entity<InputState>,
    code: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    images: crate::images::ImagesHandle,
    _qr_task: Option<Task<()>>,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<AuthEvent> for LoginView {}

impl LoginView {
    pub fn new(cfg: Rc<AppConfig>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let images = crate::images::create(false, cfg.proxy.clone(), cx);
        let mut this = LoginView {
            cfg,
            step: Step::Form,
            qr: Qr::Waiting,
            email: plain_input("Email or phone number", window, cx),
            password: masked_input("Password", window, cx),
            code: plain_input("6-digit code", window, cx),
            error: None,
            busy: false,
            images,
            _qr_task: None,
            _subs: vec![],
        };
        this.subscribe_inputs(window, cx);
        this.start_qr(cx);
        this
    }

    fn subscribe_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._subs = vec![
            cx.subscribe_in(&self.password, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_password(window, cx);
                }
            }),
            cx.subscribe_in(&self.code, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_mfa(window, cx);
                }
            }),
        ];
    }

    /// Fresh secret fields (after a submit the old entities are dropped).
    fn reset_secret_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password = masked_input("Password", window, cx);
        self.code = plain_input("6-digit code", window, cx);
        self.subscribe_inputs(window, cx);
    }

    fn start_qr(&mut self, cx: &mut Context<Self>) {
        self.qr = Qr::Waiting;
        let rx = if self.cfg.backend_ready { auth::qr_login(&client_config(&self.cfg, cx)) } else { sim::qr(cx) };
        self._qr_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let done = matches!(ev, QrEvent::Done(_) | QrEvent::Failed(_));
                let ok = this.update(cx, |this, cx| {
                    match ev {
                        QrEvent::Code(url) => {
                            this.qr = match qr_image(&url) {
                                Some(i) => Qr::Code(i),
                                None => Qr::Failed("couldn't draw the QR code".into()),
                            }
                        }
                        QrEvent::Scanned { username, avatar_url } => this.qr = Qr::Scanned { username, avatar: avatar_url },
                        QrEvent::Done(token) => this.got_token(token, cx),
                        QrEvent::Failed(why) => this.qr = Qr::Failed(why),
                    }
                    cx.notify();
                });
                if ok.is_err() || done {
                    break;
                }
            }
        }));
    }

    fn submit_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let login = self.email.read(cx).value().to_string();
        let password = take_secret(&self.password, window, cx);
        self.reset_secret_fields(window, cx);
        if login.trim().is_empty() || password.is_empty() {
            self.error = Some("Enter your email (or phone) and password.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        let cfg = self.cfg.backend_ready.then(|| client_config(&self.cfg, cx));
        cx.spawn(async move |this, cx| {
            let res = match cfg {
                Some(cfg) => auth::password_login(&cfg, &login, &password).await,
                None => sim::password(&login, &password, cx).await,
            };
            drop(password);
            let _ = this.update(cx, |this, cx| this.login_result(res, cx));
        })
        .detach();
        cx.notify();
    }

    fn submit_mfa(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Step::Mfa { ticket, use_backup, .. } = &self.step else { return };
        if self.busy {
            return;
        }
        let (ticket, backup) = (ticket.clone(), *use_backup);
        let code = take_secret(&self.code, window, cx);
        self.reset_secret_fields(window, cx);
        if code.trim().is_empty() {
            return;
        }
        self.busy = true;
        self.error = None;
        let cfg = self.cfg.backend_ready.then(|| client_config(&self.cfg, cx));
        cx.spawn(async move |this, cx| {
            let res = match cfg {
                Some(cfg) => auth::mfa_code(&cfg, &ticket, code.trim(), backup).await,
                None => sim::mfa(code.trim(), cx).await,
            };
            drop(code);
            let _ = this.update(cx, |this, cx| this.login_result(res, cx));
        })
        .detach();
        cx.notify();
    }

    fn login_result(&mut self, res: LoginResult, cx: &mut Context<Self>) {
        self.busy = false;
        match res {
            LoginResult::Done(t) => self.got_token(t, cx),
            LoginResult::Mfa { ticket, totp, sms: _, backup } => {
                self.step = Step::Mfa { ticket, totp, backup_allowed: backup, use_backup: !totp && backup };
            }
            LoginResult::Captcha => {
                self.error = Some("Discord wants a captcha for this login, which corvid can't show natively. Log in with the QR code instead (scan it with the Discord app on your phone).".into());
            }
            LoginResult::Failed(why) => self.error = Some(why.into()),
        }
        cx.notify();
    }

    fn got_token(&mut self, token: Token, cx: &mut Context<Self>) {
        self._qr_task = None;
        self.error = None;
        self.step = Step::PendingStore(token);
        cx.notify();
    }

    fn card(&self, cx: &App) -> gpui::Div {
        let p = pal(cx);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p(px(32.))
            .rounded(px(8.))
            .bg(p.sidebar)
            .shadow_lg()
            .text_color(p.text)
    }

    fn render_form(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = pal(cx);
        let form = div()
            .flex()
            .flex_col()
            .gap_3()
            .w(px(380.))
            .child(div().text_size(px(24.)).font_weight(FontWeight::BOLD).text_color(p.header).child("Welcome back!"))
            .child(div().text_color(p.text_muted).child("Log in to Discord with corvid."))
            .child(label("EMAIL OR PHONE NUMBER", cx))
            .child(Input::new(&self.email))
            .child(label("PASSWORD", cx))
            .child(Input::new(&self.password).mask_toggle())
            .child(
                Button::new("login")
                    .primary()
                    .label(if self.busy { "Logging in…" } else { "Log In" })
                    .loading(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.submit_password(window, cx))),
            );
        let qr = match &self.qr {
            Qr::Waiting => div().size(px(176.)).rounded(px(6.)).bg(p.input).flex().items_center().justify_center().child("…").into_any_element(),
            Qr::Code(i) => div().p(px(6.)).rounded(px(6.)).bg(gpui::white()).child(img(i.clone()).size(px(164.)).object_fit(ObjectFit::Contain)).into_any_element(),
            Qr::Scanned { username, avatar } => {
                let av = avatar.as_deref().map(|u| crate::ui::widgets::round_image(self.images.read(cx), u, 96., false, p.input));
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .w(px(176.))
                    .children(av)
                    .child(div().font_weight(FontWeight::BOLD).child("Check your phone!"))
                    .child(div().text_color(p.text_muted).child(SharedString::from(format!("Logging in as {username}"))))
                    .into_any_element()
            }
            Qr::Failed(why) => div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .w(px(176.))
                .child(div().text_color(p.danger).child(SharedString::from(why.clone())))
                .child(Button::new("qr-retry").label("New code").on_click(cx.listener(|this, _, _, cx| this.start_qr(cx))))
                .into_any_element(),
        };
        let side = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .w(px(240.))
            .child(qr)
            .child(div().text_size(px(20.)).font_weight(FontWeight::BOLD).child("Log in with QR Code"))
            .child(div().text_color(p.text_muted).text_center().child("Scan this with the Discord mobile app to log in instantly."));
        self.card(cx)
            .flex_row()
            .gap(px(48.))
            .items_center()
            .child(form)
            .child(div().w(px(1.)).h(px(260.)).bg(p.divider))
            .child(side)
            .into_any_element()
    }

    fn render_mfa(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = pal(cx);
        let Step::Mfa { backup_allowed, use_backup, totp, .. } = &self.step else { return div().into_any_element() };
        let (backup_allowed, use_backup, totp) = (*backup_allowed, *use_backup, *totp);
        self.card(cx)
            .w(px(440.))
            .child(div().text_size(px(22.)).font_weight(FontWeight::BOLD).child("Multi-Factor Authentication"))
            .child(div().text_color(p.text_muted).child(if use_backup {
                "Enter one of your 8-digit backup codes."
            } else {
                "Enter the 6-digit code from your authenticator app."
            }))
            .child(Input::new(&self.code))
            .child(Button::new("mfa").primary().label("Log In").loading(self.busy).on_click(cx.listener(|this, _, window, cx| this.submit_mfa(window, cx))))
            .when(backup_allowed && totp, |d| {
                d.child(
                    div()
                        .id("toggle-backup")
                        .text_color(p.link)
                        .cursor_pointer()
                        .child(if use_backup { "Use your authenticator app" } else { "Use a backup code" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Step::Mfa { use_backup, .. } = &mut this.step {
                                *use_backup = !*use_backup;
                            }
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }

}

fn label(s: &'static str, cx: &App) -> gpui::Div {
    let p = pal(cx);
    div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(p.text_muted).child(s)
}

impl Render for LoginView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        if let Step::PendingStore(token) = &self.step {
            let token = token.clone();
            let dir = self.cfg.data_dir.clone();
            let picker = cx.new(|cx| crate::ui::storage::StoragePicker::new(token, dir, false, !self.cfg.backend_ready, window, cx));
            let sub = cx.subscribe(&picker, |_, _, ev: &crate::ui::storage::StorageEvent, cx| {
                if let crate::ui::storage::StorageEvent::Done(t) = ev {
                    cx.emit(AuthEvent::LoggedIn(t.clone()));
                }
            });
            self.step = Step::Store(picker, sub);
        }
        let body = match &self.step {
            Step::Form => self.render_form(cx),
            Step::Mfa { .. } => self.render_mfa(cx),
            Step::Store(picker, _) => picker.clone().into_any_element(),
            Step::PendingStore(_) => div().into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(p.rail)
            .child(body)
            .when_some(self.error.clone(), |d, e| d.child(div().max_w(px(560.)).text_color(p.danger).child(e)))
    }
}

/// Unlock a passphrase-encrypted token.
pub struct UnlockView {
    cfg: Rc<AppConfig>,
    pass: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    _sub: gpui::Subscription,
}

impl EventEmitter<AuthEvent> for UnlockView {}

impl UnlockView {
    pub fn new(cfg: Rc<AppConfig>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pass = masked_input("Passphrase", window, cx);
        let sub = Self::sub(&pass, window, cx);
        pass.update(cx, |s, cx| s.focus(window, cx));
        UnlockView { cfg, pass, error: None, busy: false, _sub: sub }
    }

    fn sub(pass: &Entity<InputState>, window: &mut Window, cx: &mut Context<Self>) -> gpui::Subscription {
        cx.subscribe_in(pass, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.unlock(window, cx);
            }
        })
    }

    fn unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let secret = take_secret(&self.pass, window, cx);
        self.pass = masked_input("Passphrase", window, cx);
        self._sub = Self::sub(&self.pass, window, cx);
        self.pass.update(cx, |s, cx| s.focus(window, cx));
        if secret.is_empty() {
            return;
        }
        self.busy = true;
        self.error = None;
        let dir = self.cfg.data_dir.clone();
        cx.spawn(async move |this, cx| {
            let res = auth::unlock_token(&dir, &secret).await;
            drop(secret);
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(t) => cx.emit(AuthEvent::LoggedIn(t)),
                    Err(_) => this.error = Some("That passphrase didn't unlock the saved login.".into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn forget(&mut self, cx: &mut Context<Self>) {
        let dir = self.cfg.data_dir.clone();
        cx.spawn(async move |this, cx| {
            let res = auth::delete_token(&dir).await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => cx.emit(AuthEvent::LoggedOut),
                Err(e) => {
                    this.error = Some(format!("Couldn't delete the saved login: {e}").into());
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for UnlockView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        div().size_full().flex().items_center().justify_center().bg(p.rail).child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .w(px(420.))
                .p(px(32.))
                .rounded(px(8.))
                .bg(p.sidebar)
                .shadow_lg()
                .child(crate::icons::icon(crate::icons::LOCK_KEYHOLE, 32., p.accent))
                .child(div().text_size(px(22.)).font_weight(FontWeight::BOLD).child("Unlock corvid"))
                .child(div().text_color(p.text_muted).child("Your login is encrypted with a passphrase."))
                .child(Input::new(&self.pass).mask_toggle())
                .child(Button::new("unlock").primary().label("Unlock").loading(self.busy).on_click(cx.listener(|this, _, window, cx| this.unlock(window, cx))))
                .when_some(self.error.clone(), |d, e| d.child(div().text_color(p.danger).child(e)))
                .child(
                    div()
                        .id("forget")
                        .text_color(p.text_faint)
                        .text_size(px(13.))
                        .cursor_pointer()
                        .hover(|s| s.text_color(p.danger))
                        .child("Log out and forget the saved login")
                        .on_click(cx.listener(|this, _, _, cx| this.forget(cx))),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strength_levels() {
        assert_eq!(strength("abc").0, "weak");
        assert_eq!(strength("abcdefgh1").0, "okay");
        assert_eq!(strength("correct horse battery staple").0, "strong");
    }
    #[test]
    fn qr_renders() {
        let i = qr_image("https://discord.com/ra/abcdef").unwrap();
        assert!(i.as_bytes(0).is_some());
    }
}

/// Stand-ins for the auth flows while corvid-discord isn't implemented
/// (`--demo` and its login screen). Nothing leaves the machine.
mod sim {
    use corvid_discord::auth::{LoginResult, QrEvent};
    use corvid_discord::Token;
    use gpui::AsyncApp;
    use std::time::Duration;

    pub fn qr(cx: &mut gpui::App) -> async_channel::Receiver<QrEvent> {
        let (tx, rx) = async_channel::unbounded();
        let timer = cx.background_executor().clone();
        cx.background_executor().spawn(async move {
            let _ = tx.send(QrEvent::Code("https://discord.com/ra/corvid-demo-this-is-not-a-real-login".into())).await;
            timer.timer(Duration::from_secs(6)).await;
            let _ = tx.send(QrEvent::Scanned { username: "corvid_demo".into(), avatar_url: None }).await;
            // Stays "scanned": confirming happens on the phone in real life.
            timer.timer(Duration::from_secs(3600)).await;
        })
        .detach();
        rx
    }

    pub async fn password(login: &str, password: &str, cx: &mut AsyncApp) -> LoginResult {
        cx.background_executor().timer(Duration::from_millis(500)).await;
        if login.contains("captcha") {
            LoginResult::Captcha
        } else if password.len() < 4 {
            LoginResult::Failed("Login or password is invalid.".into())
        } else {
            LoginResult::Mfa { ticket: "demo".into(), totp: true, sms: false, backup: true }
        }
    }

    pub async fn mfa(code: &str, cx: &mut AsyncApp) -> LoginResult {
        cx.background_executor().timer(Duration::from_millis(400)).await;
        if code == "123456" || code.len() == 8 {
            LoginResult::Done(Token::new("demo-token".into()))
        } else {
            LoginResult::Failed("Invalid two-factor code (the demo accepts 123456).".into())
        }
    }
}
