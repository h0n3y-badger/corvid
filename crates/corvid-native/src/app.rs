//! The window's root view: decides between the login, unlock and main
//! screens, and owns the session once logged in.
// SPDX-License-Identifier: MIT

use crate::backend::Backend;
use crate::session::Session;
use crate::settings::UiSettings;
use crate::theme::pal;
use crate::ui::login::{AuthEvent, LoginView, UnlockView};
use crate::ui::main_view::MainView;
use corvid_discord::auth::{self, StoredToken};
use corvid_discord::{ClientConfig, Token};
use gpui::{div, prelude::*, px, Context, Entity, FontWeight, SharedString, Subscription, Window};
use std::path::PathBuf;
use std::rc::Rc;

pub struct AppConfig {
    pub demo: bool,
    pub data_dir: PathBuf,
    pub proxy: String,
    /// corvid-discord's runtime is implemented (its `harden_process` ran).
    pub backend_ready: bool,
    /// `--demo-login`: start on the (simulated) login screen.
    pub demo_login: bool,
    /// The debug sandbox's options (`--debug` / `--demo`); None in tests
    /// (an in-memory sandbox) and in live mode.
    pub sandbox: Option<crate::sandbox::Options>,
}

enum Phase {
    Loading,
    NotReady,
    Login(Entity<LoginView>),
    Unlock(Entity<UnlockView>),
    Main(Entity<MainView>),
}

pub struct CorvidApp {
    cfg: Rc<AppConfig>,
    phase: Phase,
    /// Kept so the token storage can be changed in settings; zeroized on drop.
    token: Option<Token>,
    _subs: Vec<Subscription>,
}

/// The process-wide message log (one `MsgLog` per store directory: two in
/// one process would race on compaction). Opened on first live use.
static MESSAGE_LOG: std::sync::OnceLock<std::sync::Arc<corvid_mods::msglog::Logger>> = std::sync::OnceLock::new();

/// The message log if it was opened (live mode with the logger on).
pub fn message_log_if_open() -> Option<std::sync::Arc<corvid_mods::msglog::Logger>> {
    MESSAGE_LOG.get().cloned()
}

pub fn message_log(cfg: &AppConfig) -> std::sync::Arc<corvid_mods::msglog::Logger> {
    MESSAGE_LOG.get_or_init(|| {
        let paths = corvid_core::Paths::from_env();
        std::sync::Arc::new(corvid_mods::msglog::Logger::open(paths.msglog_dir, &cfg.proxy, &Default::default()))
    })
    .clone()
}

pub fn client_config(cfg: &AppConfig, cx: &gpui::App) -> ClientConfig {
    let logger = cx.global::<UiSettings>().message_logger && !cfg.demo;
    let log_hooks = logger.then(|| corvid_discord::msglog_hook::Hooks(message_log(cfg)));
    let log_hooks = log_hooks.map(|h| {
        // Arc<Logger> → Arc<dyn LogHooks>.
        let dynh: std::sync::Arc<dyn corvid_discord::msglog_hook::LogHooks> = h.0;
        corvid_discord::msglog_hook::Hooks(dynh)
    });
    ClientConfig {
        data_dir: cfg.data_dir.clone(),
        proxy: cfg.proxy.clone(),
        locale: "en-US".into(),
        status: corvid_discord::model::Status::Online,
        log_deletes: cx.global::<UiSettings>().message_logger,
        log_hooks,
    }
}

impl CorvidApp {
    pub fn new(cfg: AppConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = Rc::new(cfg);
        let mut this = CorvidApp { cfg: cfg.clone(), phase: Phase::Loading, token: None, _subs: vec![] };
        if cfg.demo && cfg.demo_login {
            this.show_login(window, cx);
        } else if cfg.demo {
            this.start_demo(window, cx);
        } else if !cfg.backend_ready {
            this.phase = Phase::NotReady;
        } else {
            let dir = cfg.data_dir.clone();
            cx.spawn_in(window, async move |this, cx| {
                let stored = auth::load_token(&dir).await;
                let _ = this.update_in(cx, |this, window, cx| match stored {
                    StoredToken::Found(t) => this.start_live(t, window, cx),
                    StoredToken::NeedPassphrase => this.show_unlock(window, cx),
                    StoredToken::None => this.show_login(window, cx),
                });
            })
            .detach();
        }
        this
    }

    fn start_demo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let world = match &self.cfg.sandbox {
            Some(o) => crate::sandbox::World::load(o),
            None => crate::sandbox::World::seed(),
        };
        let (backend, rx) = Backend::sandbox(world, self.cfg.sandbox.clone(), self.cfg.data_dir.clone());
        let images = crate::images::create(true, String::new(), cx);
        let session = cx.new(|cx| Session::new(backend, vec![rx], images, cx));
        self.show_main(session, window, cx);
    }

    fn start_live(&mut self, token: Token, window: &mut Window, cx: &mut Context<Self>) {
        if self.cfg.demo || corvid_discord::offline::active() {
            // Never a live client in sandbox mode, whatever asked for one.
            log::error!("start_live refused in sandbox mode");
            drop(token);
            self.start_demo(window, cx);
            return;
        }
        let (client, rx) = corvid_discord::Client::start(token.clone(), client_config(&self.cfg, cx));
        self.token = Some(token);
        let (backend, local) = Backend::live(client, self.cfg.data_dir.clone());
        let images = crate::images::create(false, self.cfg.proxy.clone(), cx);
        let session = cx.new(|cx| Session::new(backend, vec![rx, local], images, cx));
        self.show_main(session, window, cx);
    }

    fn show_main(&mut self, session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = self.cfg.clone();
        let token = self.token.clone();
        let view = cx.new(|cx| MainView::new(session.clone(), cfg, token, window, cx));
        self._subs = vec![cx.subscribe_in(&session, window, |this, _, ch: &crate::session::Changes, window, cx| {
            if let Some(why) = &ch.logged_out {
                log::info!("logged out: {why}");
                this.token = None;
                this.show_login(window, cx);
            }
        })];
        self._subs.push(cx.subscribe_in(&view, window, |this, _, ev: &AuthEvent, window, cx| {
            if let AuthEvent::LoggedOut = ev {
                this.token = None;
                this.show_login(window, cx);
            }
        }));
        self.phase = Phase::Main(view);
        cx.notify();
    }

    fn show_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = self.cfg.clone();
        let view = cx.new(|cx| LoginView::new(cfg, window, cx));
        self._subs = vec![cx.subscribe_in(&view, window, Self::on_auth)];
        self.phase = Phase::Login(view);
        cx.notify();
    }

    fn show_unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = self.cfg.clone();
        let view = cx.new(|cx| UnlockView::new(cfg, window, cx));
        self._subs = vec![cx.subscribe_in(&view, window, Self::on_auth)];
        self.phase = Phase::Unlock(view);
        cx.notify();
    }

    fn on_auth<V>(&mut self, _: &Entity<V>, ev: &AuthEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            AuthEvent::LoggedIn(t) if !self.cfg.backend_ready => {
                self.token = Some(t.clone());
                self.start_demo(window, cx)
            }
            AuthEvent::LoggedIn(t) => self.start_live(t.clone(), window, cx),
            AuthEvent::LoggedOut => self.show_login(window, cx),
        }
    }

    pub fn token(&self) -> Option<&Token> {
        self.token.as_ref()
    }
}

impl Render for CorvidApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let body = match &self.phase {
            Phase::Main(v) => v.clone().into_any_element(),
            Phase::Login(v) => v.clone().into_any_element(),
            Phase::Unlock(v) => v.clone().into_any_element(),
            Phase::Loading => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(p.text_muted)
                .child("Starting…")
                .into_any_element(),
            Phase::NotReady => div()
                .size_full()
                .flex()
                .flex_col()
                .gap_3()
                .items_center()
                .justify_center()
                .text_color(p.text)
                .child(div().text_size(px(22.)).font_weight(FontWeight::BOLD).child("The native Discord backend isn't built yet"))
                .child(div().text_color(p.text_muted).max_w(px(520.)).child(SharedString::from(
                    "corvid-discord (gateway, REST and login) is still being implemented. Run `corvid-native --demo` to try the UI with a synthetic account, or use the web build (`corvid`) meanwhile.",
                )))
                .into_any_element(),
        };
        div().size_full().bg(p.chat).text_color(p.text).font_family(gpui_component::ActiveTheme::theme(&**cx).font_family.clone()).child(body)
    }
}
