//! corvid-native: corvid's GPU-rendered Discord client (GPUI).
//!
//! `corvid-native` logs in (or unlocks the stored login) and talks to
//! Discord natively through corvid-discord; `corvid-native --demo` runs the
//! whole UI against a synthetic local account with no network access.
// SPDX-License-Identifier: MIT

mod app;
mod assets;
mod backend;
mod demo;
mod fmt;
mod icons;
mod images;
mod lottie;
mod md;
mod media;
mod sandbox;
mod session;
mod settings;
mod theme;
mod ui;
#[cfg(test)]
mod shots;

use gpui::{px, size, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions};
use std::sync::OnceLock;
use std::time::Instant;

pub static STARTED: OnceLock<Instant> = OnceLock::new();

const USAGE: &str = "\
usage: corvid-native [--debug [--debug-dir DIR] [--debug-reset] [--debug-script FILE]]
       corvid-native --demo | --demo-login
       corvid-native [--debug-dir DIR] --debug-cmd 'COMMAND'

  --debug              offline debug sandbox: fake servers, channels, users and
                       messages; no Discord connection, no token store, and its
                       own data dir (not ~/.config/corvid). Saved on exit and
                       restored on the next start. F12 opens the debug panel.
  --debug-dir DIR      sandbox data dir (default $XDG_DATA_HOME/corvid-sandbox)
  --debug-reset        start the sandbox from its seed (discards the saved one)
  --debug-script FILE  run sandbox commands from FILE once the UI is up
                       (one per line; `wait MS` pauses; lines starting with //
                       are comments)
  --debug-cmd 'CMD'    send one command to a running sandbox through
                       DIR/control.sock and print the reply
  --demo               the sandbox from its seed, nothing saved
  --demo-login         --demo, starting on the (simulated) login screen
";

fn usage(code: i32) -> ! {
    eprintln!("{USAGE}\n{}", sandbox::script::HELP);
    std::process::exit(code);
}

fn main() {
    STARTED.get_or_init(Instant::now);
    // First thing: before any secret can exist in this process.
    corvid_discord::auth::harden_process();
    let backend_ready = true;
    let mut log = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,naga=warn,wgpu=warn,blade=warn"));
    // Crates whose debug output can contain the token or other secrets
    // (D-Bus/keyring traffic, HTTP headers, gateway frames) stay at warn
    // whatever RUST_LOG says.
    for m in ["zbus", "oo7", "tracing", "reqwest", "hyper", "hyper_util", "h2", "tungstenite", "tokio_tungstenite", "rustls"] {
        log.filter_module(m, log::LevelFilter::Warn);
    }
    log.init();

    let mut demo = false;
    let mut demo_login = false;
    let mut debug = false;
    let mut debug_dir: Option<std::path::PathBuf> = None;
    let mut reset = false;
    let mut script: Option<std::path::PathBuf> = None;
    let mut cmd: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().unwrap_or_else(|| {
            eprintln!("corvid-native: {name} needs a value");
            usage(2)
        });
        match a.as_str() {
            "--demo" => demo = true,
            "--demo-login" => {
                demo = true;
                demo_login = true;
            }
            "--debug" => debug = true,
            "--debug-dir" => debug_dir = Some(value("--debug-dir").into()),
            "--debug-reset" => reset = true,
            "--debug-script" => script = Some(value("--debug-script").into()),
            "--debug-cmd" => cmd = Some(value("--debug-cmd")),
            "-h" | "--help" => usage(0),
            _ => usage(2),
        }
    }
    let sandbox_dir = debug_dir.clone().unwrap_or_else(sandbox::Options::default_dir);
    if let Some(cmd) = cmd {
        match sandbox::life::send_command(&sandbox_dir.join("control.sock"), &cmd) {
            Ok(out) => {
                println!("{out}");
                std::process::exit(if out.starts_with("error:") { 1 } else { 0 });
            }
            Err(e) => {
                eprintln!("corvid-native: {e}");
                std::process::exit(1);
            }
        }
    }
    // Any sandbox flag means the sandbox: never the live client by accident.
    let sandbox_on = debug || demo || debug_dir.is_some() || reset || script.is_some();

    let (data_dir, proxy, sandbox) = if sandbox_on {
        // Before anything could reach Discord or the token store.
        corvid_discord::offline::enter();
        let opts = sandbox::Options { dir: sandbox_dir, persist: !demo || debug, reset, script, socket: true };
        log::info!("debug sandbox in {} (offline: no Discord, no token store)", opts.dir.display());
        (opts.dir.clone(), String::new(), Some(opts))
    } else {
        let paths = corvid_core::Paths::from_env();
        let proxy = corvid_core::settings::host_options(&corvid_core::settings::load(&paths.settings_file)).proxy;
        (paths.data_dir.clone(), proxy, None)
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700));
    }
    let demo = sandbox.is_some();
    // The sandbox simulates logins and token storage too.
    let backend_ready = backend_ready && !demo;

    log::debug!("startup: platform init at {:.0} ms", ms());
    gpui_platform::application().with_assets(assets::Assets).run(move |cx| {
        log::debug!("startup: app running at {:.0} ms", ms());
        gpui_component::init(cx);
        cx.set_global(settings::UiSettings::load(&data_dir));
        theme::apply(theme::load(&data_dir), cx);
        theme::watch(data_dir.clone(), cx);
        ui::actions::bind(cx);
        log::debug!("startup: theme+fonts ready at {:.0} ms", ms());

        let cfg = app::AppConfig { demo, data_dir: data_dir.clone(), proxy: proxy.clone(), backend_ready, demo_login, sandbox: sandbox.clone() };
        let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("corvid".into()), ..Default::default() }),
            app_id: Some("corvid-native".into()),
            window_min_size: Some(size(px(940.), px(500.))),
            ..Default::default()
        };
        let task = cx.open_window(opts, |window, cx| {
            log::debug!("startup: window created at {:.0} ms", ms());
            let view = cx.new(|cx| app::CorvidApp::new(cfg, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        });
        cx.spawn(async move |cx| {
            if let Err(e) = task.await {
                eprintln!("corvid-native: couldn't open a window: {e:#}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
}

/// Milliseconds since process start (startup logging).
fn ms() -> f64 {
    STARTED.get().map(|t| t.elapsed().as_secs_f64() * 1000.).unwrap_or(0.)
}
