//! "Where should corvid keep your login?" — used after login and from
//! settings (change token storage).
//!
//! Keyring found → keyring (named), passphrase as the alternative.
//! No keyring → explain, and offer (a) set one up + "Check again",
//! (b) passphrase, (c) don't save — (c) behind a final warning.
// SPDX-License-Identifier: MIT

use crate::theme::pal;
use corvid_discord::auth::{self, TokenStorage};
use corvid_discord::Token;
use gpui::{div, prelude::*, px, App, Context, Entity, EventEmitter, FontWeight, SharedString, Window};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::Disableable;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::radio::Radio;
use std::path::PathBuf;
use zeroize::Zeroizing;

pub enum StorageEvent {
    /// Saved (or session-only accepted): carry on with this token.
    Done(Token),
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Choice {
    Keyring,
    SetupKeyring,
    Passphrase,
    SessionOnly,
}

pub struct StoragePicker {
    token: Token,
    data_dir: PathBuf,
    keyring: Option<bool>,
    provider: Option<&'static str>,
    choice: Choice,
    confirm_session_only: bool,
    pass1: Entity<InputState>,
    pass2: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    cancellable: bool,
    /// Demo mode (or no backend): detect the keyring from /proc only and
    /// pretend to save.
    simulate: bool,
    checked_once: bool,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<StorageEvent> for StoragePicker {}

/// Which Secret Service provider seems to be running (best effort, from
/// /proc; only used for the label).
pub fn detect_provider() -> Option<&'static str> {
    let rd = std::fs::read_dir("/proc").ok()?;
    let mut found = None;
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(e.path().join("comm")) else { continue };
        let name = match comm.trim() {
            "kwalletd6" | "kwalletd5" | "ksecretd" => "KWallet",
            "gnome-keyring-d" | "gnome-keyring-daemon" => "GNOME Keyring",
            "keepassxc" => "KeePassXC",
            _ => continue,
        };
        found = Some(name);
        if name == "KWallet" {
            break;
        }
    }
    found
}

impl StoragePicker {
    pub fn new(token: Token, data_dir: PathBuf, cancellable: bool, simulate: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = StoragePicker {
            token,
            data_dir,
            keyring: None,
            provider: None,
            choice: Choice::Passphrase,
            confirm_session_only: false,
            pass1: cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Passphrase")),
            pass2: cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Repeat passphrase")),
            error: None,
            busy: false,
            cancellable,
            simulate,
            checked_once: false,
            _subs: vec![],
        };
        this.subscribe(window, cx);
        this.check(cx);
        this
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._subs = vec![
            cx.subscribe_in(&self.pass1, window, |_, _, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&self.pass2, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.save(window, cx);
                }
            }),
        ];
    }

    fn reset_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for f in [&self.pass1, &self.pass2] {
            f.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.pass1 = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Passphrase"));
        self.pass2 = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Repeat passphrase"));
        self.subscribe(window, cx);
    }

    /// (Re-)run `keyring_available()`.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        self.keyring = None;
        let simulate = self.simulate;
        cx.spawn(async move |this, cx| {
            let (ok, provider) = if simulate {
                let p = cx.background_spawn(async { detect_provider() }).await;
                (p.is_some(), p)
            } else {
                let ok = auth::keyring_available().await;
                (ok, if ok { cx.background_spawn(async { detect_provider() }).await } else { None })
            };
            let _ = this.update(cx, |this, cx| {
                this.keyring = Some(ok);
                this.provider = provider;
                let first = !this.checked_once;
                this.checked_once = true;
                this.choice = match (ok, this.choice) {
                    (true, Choice::SetupKeyring) => Choice::Keyring,
                    (true, _) if first => Choice::Keyring,
                    (false, Choice::Keyring) => Choice::SetupKeyring,
                    (false, _) if first => Choice::SetupKeyring,
                    (_, c) => c,
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Tests: pin the detection result and the visible step.
    #[cfg(test)]
    pub fn force(&mut self, keyring: bool, provider: Option<&'static str>, choice: Choice, confirm_session_only: bool, cx: &mut Context<Self>) {
        self.keyring = Some(keyring);
        self.provider = provider;
        self.checked_once = true;
        self.choice = choice;
        self.confirm_session_only = confirm_session_only;
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let how = match self.choice {
            Choice::Keyring if self.keyring == Some(true) => TokenStorage::Keyring,
            Choice::Keyring | Choice::SetupKeyring => {
                self.error = Some("No keyring yet: set one up and press \"Check again\", or pick another option.".into());
                cx.notify();
                return;
            }
            Choice::Passphrase => {
                let a = Zeroizing::new(self.pass1.read(cx).value().to_string());
                let b = Zeroizing::new(self.pass2.read(cx).value().to_string());
                self.reset_fields(window, cx);
                if a.chars().count() < 8 {
                    self.error = Some("Use a passphrase of at least 8 characters.".into());
                    cx.notify();
                    return;
                }
                if *a != *b {
                    self.error = Some("The passphrases don't match.".into());
                    cx.notify();
                    return;
                }
                TokenStorage::Passphrase(a)
            }
            Choice::SessionOnly => {
                if !self.confirm_session_only {
                    self.confirm_session_only = true;
                    cx.notify();
                    return;
                }
                TokenStorage::SessionOnly
            }
        };
        self.busy = true;
        self.error = None;
        let dir = self.data_dir.clone();
        let token = self.token.clone();
        let simulate = self.simulate;
        cx.spawn(async move |this, cx| {
            let res = if simulate {
                drop(how);
                cx.background_executor().timer(std::time::Duration::from_millis(300)).await;
                Ok(())
            } else {
                auth::save_token(&dir, &token, how).await
            };
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(()) => cx.emit(StorageEvent::Done(token)),
                    Err(e) => this.error = Some(format!("Couldn't store the login: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn pick(&mut self, c: Choice, cx: &mut Context<Self>) {
        self.choice = c;
        self.error = None;
        cx.notify();
    }

    fn passphrase_fields(&self, cx: &App) -> gpui::Div {
        let p = pal(cx);
        let pass = self.pass1.read(cx).value().to_string();
        let (word, level) = crate::ui::login::strength(&pass);
        let c = [p.danger, p.warning, p.success][level as usize];
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pl(px(28.))
            .child(Input::new(&self.pass1).mask_toggle())
            .child(Input::new(&self.pass2).mask_toggle())
            .child(div().text_size(px(12.)).text_color(p.text_faint).child(
                "Asked every time corvid starts. Argon2id + XChaCha20-Poly1305; a forgotten passphrase means logging in again.",
            ))
            .when(!pass.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .items_center()
                        .text_size(px(12.))
                        .child(div().h(px(4.)).w(px(40. + level as f32 * 40.)).rounded_full().bg(c))
                        .child(div().text_color(c).child(SharedString::from(format!("Strength: {word}")))),
                )
            })
    }
}

impl Render for StoragePicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let title = div().text_size(px(22.)).font_weight(FontWeight::BOLD).text_color(p.header).child("Where should corvid keep your login?");
        let mut card = div().flex().flex_col().gap_3().w(px(540.)).p(px(32.)).rounded(px(8.)).bg(p.sidebar).shadow_lg().text_color(p.text);

        // Final warning for "don't save".
        if self.confirm_session_only {
            return card
                .child(div().flex().flex_row().gap_2().items_center().child(crate::icons::icon(crate::icons::ALERT, 24., p.warning)).child(
                    div().text_size(px(20.)).font_weight(FontWeight::BOLD).child("Use this session only?"),
                ))
                .child(div().text_color(p.text).child(
                    "Without a keyring or passphrase, your login is kept only for this session. You'll have to log in again next time you start corvid.",
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap_2()
                        .child(Button::new("warn-cancel").label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_session_only = false;
                            cx.notify();
                        })))
                        .child(Button::new("warn-ok").danger().label("Use this session only").loading(self.busy).on_click(cx.listener(|this, _, window, cx| this.save(window, cx)))),
                )
                .into_any_element();
        }

        card = card.child(title).child(div().text_color(p.text_muted).child(
            "corvid isn't a browser: your Discord token never goes into a plain file.",
        ));
        let choice = self.choice;
        match self.keyring {
            None => card = card.child(div().text_color(p.text_faint).child("Looking for a system keyring (Secret Service)…")),
            Some(true) => {
                let name = match self.provider {
                    Some(n) => format!("System keyring ({n} / Secret Service) — recommended"),
                    None => "System keyring (Secret Service) — recommended".into(),
                };
                card = card
                    .child(Radio::new("st-keyring").label(name).checked(choice == Choice::Keyring).on_click(cx.listener(|this, _, _, cx| this.pick(Choice::Keyring, cx))))
                    .when(choice == Choice::Keyring, |d| {
                        d.child(div().pl(px(28.)).text_size(px(12.)).text_color(p.text_faint).child("Unlocked with your desktop login; nothing to type at startup."))
                    })
                    .child(Radio::new("st-pass").label("Encrypt with a passphrase instead").checked(choice == Choice::Passphrase).on_click(cx.listener(|this, _, _, cx| this.pick(Choice::Passphrase, cx))))
                    .when(choice == Choice::Passphrase, |d| d.child(self.passphrase_fields(cx)))
                    .child(
                        div()
                            .id("st-none-link")
                            .text_size(px(13.))
                            .text_color(p.text_faint)
                            .cursor_pointer()
                            .hover(|s| s.text_color(p.text))
                            .child("Don't save my login")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.choice = Choice::SessionOnly;
                                this.confirm_session_only = true;
                                cx.notify();
                            })),
                    );
            }
            Some(false) => {
                card = card
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(p.warning.opacity(0.1))
                            .child(crate::icons::icon(crate::icons::ALERT, 18., p.warning))
                            .child(div().flex_1().text_color(p.text).child("No secret service or keyring was detected on this desktop.")),
                    )
                    .child(Radio::new("st-setup").label("Set up a keyring (recommended)").checked(choice == Choice::SetupKeyring).on_click(cx.listener(|this, _, _, cx| this.pick(Choice::SetupKeyring, cx))))
                    .when(choice == Choice::SetupKeyring, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .pl(px(28.))
                                .text_size(px(13.))
                                .text_color(p.text_muted)
                                .child("corvid works with any org.freedesktop.secrets provider:")
                                .child("• KWallet (KDE): install kwallet, then log out and back in or start kwalletd6")
                                .child("• KeePassXC: Settings → Secret Service Integration → enable, keep a database unlocked")
                                .child("• GNOME Keyring: install gnome-keyring and start it with your session")
                                .child(div().pt(px(6.)).child(Button::new("st-check").label("Check again").on_click(cx.listener(|this, _, _, cx| this.check(cx))))),
                        )
                    })
                    .child(Radio::new("st-pass").label("Encrypt with a passphrase").checked(choice == Choice::Passphrase).on_click(cx.listener(|this, _, _, cx| this.pick(Choice::Passphrase, cx))))
                    .when(choice == Choice::Passphrase, |d| d.child(self.passphrase_fields(cx)))
                    .child(Radio::new("st-none").label("Don't save").checked(choice == Choice::SessionOnly).on_click(cx.listener(|this, _, _, cx| this.pick(Choice::SessionOnly, cx))));
            }
        }
        let can_continue = !(choice == Choice::SetupKeyring || self.keyring.is_none());
        card.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap_2()
                .when(self.cancellable, |d| d.child(Button::new("st-cancel").label("Cancel").on_click(cx.listener(|_, _, _, cx| cx.emit(StorageEvent::Cancelled)))))
                .child(
                    Button::new("st-save")
                        .primary()
                        .label("Continue")
                        .disabled(!can_continue)
                        .loading(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                ),
        )
        .when_some(self.error.clone(), |d, e| d.child(div().text_color(p.danger).child(e)))
        .into_any_element()
    }
}
