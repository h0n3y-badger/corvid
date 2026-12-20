//! Native palette: `<data_dir>/native-theme.toml`, Catppuccin Mocha by default.
//! Colors are "#rrggbb" or "#rrggbbaa". Missing keys keep the default, so a
//! theme file only needs the colors it changes. The file is watched and
//! reloaded live.
// SPDX-License-Identifier: MIT

use gpui::{App, Global, Hsla, Rgba};
use std::path::{Path, PathBuf};

macro_rules! palette {
    ($($name:ident = $hex:literal),* $(,)?) => {
        /// Resolved colors, cheap to copy into render code (`pal(cx)`).
        #[derive(Clone, Copy, Debug)]
        pub struct Pal { $(pub $name: Hsla,)* }

        /// The TOML form: every key optional.
        #[derive(serde::Deserialize, Default)]
        #[serde(default)]
        struct PalFile { $($name: Option<String>,)* }

        impl Default for Pal {
            fn default() -> Self { Pal { $($name: hex($hex).unwrap(),)* } }
        }

        impl Pal {
            fn from_file(f: &PalFile) -> Self {
                let d = Pal::default();
                Pal { $($name: f.$name.as_deref().and_then(hex).unwrap_or(d.$name),)* }
            }
            /// The default theme file, every key with its Mocha value.
            pub fn template() -> String {
                let mut s = String::from("# corvid native theme (Catppuccin Mocha defaults). Delete a line to keep the default.\n[colors]\n");
                $(s.push_str(&format!("{} = \"{}\"\n", stringify!($name), $hex));)*
                s
            }
        }
    };
}

palette! {
    // Surfaces.
    rail = "#11111b",          // crust
    sidebar = "#181825",       // mantle
    chat = "#1e1e2e",          // base
    panel = "#181825",         // member list, user panel
    elevated = "#11111b",      // popovers, menus, tooltips
    input = "#313244",         // surface0
    hover = "#3132447f",       // surface0 50%
    selected = "#45475a",      // surface1
    border = "#313244",
    divider = "#313244",
    // Text.
    text = "#cdd6f4",
    text_muted = "#a6adc8",    // subtext0
    text_faint = "#7f849c",    // overlay1
    channel = "#9399b2",       // overlay2: idle channel names
    header = "#cdd6f4",
    // Accents.
    accent = "#cba6f7",        // mauve
    accent_fg = "#11111b",
    link = "#89b4fa",          // blue
    mention_fg = "#b4befe",    // lavender
    mention_bg = "#b4befe26",
    mention_row_bg = "#f9e2af14",
    mention_row_bar = "#f9e2af",
    highlight_row_bg = "#89b4fa1f",
    danger = "#f38ba8",
    success = "#a6e3a1",
    warning = "#f9e2af",
    online = "#a6e3a1",
    idle = "#f9e2af",
    dnd = "#f38ba8",
    offline = "#6c7086",
    streaming = "#cba6f7",
    speaking = "#a6e3a1",
    code_bg = "#181825",
    code_border = "#313244",
    spoiler = "#585b70",
    deleted_bg = "#f38ba814",
    deleted_fg = "#f38ba8",
    edit_history = "#7f849c",
    badge = "#f38ba8",
    badge_fg = "#11111b",
    embed_bg = "#181825",
    new_divider = "#f38ba8",
    folder = "#89b4fa",
    scrollbar = "#45475a",
}

impl Global for Pal {}

pub fn pal(cx: &App) -> Pal {
    *cx.global::<Pal>()
}

/// Parse "#rgb", "#rrggbb" or "#rrggbbaa".
pub fn hex(s: &str) -> Option<Hsla> {
    let s = s.trim().trim_start_matches('#');
    let v = u32::from_str_radix(s, 16).ok()?;
    let rgba = match s.len() {
        3 => {
            let (r, g, b) = ((v >> 8) & 0xf, (v >> 4) & 0xf, v & 0xf);
            ((r * 17) << 24) | ((g * 17) << 16) | ((b * 17) << 8) | 0xff
        }
        6 => (v << 8) | 0xff,
        8 => v,
        _ => return None,
    };
    Some(Hsla::from(Rgba {
        r: ((rgba >> 24) & 0xff) as f32 / 255.,
        g: ((rgba >> 16) & 0xff) as f32 / 255.,
        b: ((rgba >> 8) & 0xff) as f32 / 255.,
        a: (rgba & 0xff) as f32 / 255.,
    }))
}

/// A Discord role/embed color (0xRRGGBB).
pub fn rgb_u32(c: u32) -> Hsla {
    Hsla::from(Rgba {
        r: ((c >> 16) & 0xff) as f32 / 255.,
        g: ((c >> 8) & 0xff) as f32 / 255.,
        b: (c & 0xff) as f32 / 255.,
        a: 1.,
    })
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct ThemeFile {
    colors: PalFile,
}

pub fn theme_path(data_dir: &Path) -> PathBuf {
    data_dir.join("native-theme.toml")
}

/// Load the palette (defaults when the file is missing or broken; a broken
/// file is logged, never fatal).
pub fn load(data_dir: &Path) -> Pal {
    let path = theme_path(data_dir);
    match std::fs::read_to_string(&path) {
        Ok(s) => match toml::from_str::<ThemeFile>(&s) {
            Ok(f) => Pal::from_file(&f.colors),
            Err(e) => {
                log::warn!("{}: {e}", path.display());
                Pal::default()
            }
        },
        Err(_) => Pal::default(),
    }
}

/// Install the palette as a global and push it into gpui-component's theme.
pub fn apply(p: Pal, cx: &mut App) {
    cx.set_global(p);
    use gpui_component::theme::{Theme, ThemeMode};
    if !cx.has_global::<Theme>() || !Theme::global(cx).is_dark() {
        Theme::change(ThemeMode::Dark, None, cx);
    }
    let font_size = cx.global::<crate::settings::UiSettings>().font_size;
    let (ui_font, mono_font) = fonts(cx);
    Theme::update(cx, |t| {
        let c = &mut t.colors;
        c.background = p.chat;
        c.foreground = p.text;
        c.border = p.border;
        c.input = p.input;
        c.ring = p.accent;
        c.caret = p.text;
        c.selection = p.link.opacity(0.35);
        c.accent = p.hover;
        c.accent_foreground = p.text;
        c.muted = p.input;
        c.muted_foreground = p.text_muted;
        c.popover = p.elevated;
        c.popover_foreground = p.text;
        c.primary = p.accent;
        c.primary_hover = p.accent.opacity(0.85);
        c.primary_active = p.accent.opacity(0.7);
        c.primary_foreground = p.accent_fg;
        c.secondary = p.input;
        c.secondary_hover = p.selected;
        c.secondary_active = p.selected;
        c.secondary_foreground = p.text;
        c.danger = p.danger;
        c.danger_hover = p.danger.opacity(0.85);
        c.danger_active = p.danger.opacity(0.7);
        c.danger_foreground = p.accent_fg;
        c.success = p.success;
        c.success_foreground = p.accent_fg;
        c.link = p.link;
        c.link_hover = p.link;
        c.link_active = p.link;
        c.list = p.sidebar;
        c.list_hover = p.hover;
        c.list_active = p.selected;
        c.list_active_border = p.accent;
        c.scrollbar = gpui::transparent_black();
        c.scrollbar_thumb = p.scrollbar;
        c.scrollbar_thumb_hover = p.text_faint;
        c.switch = p.selected;
        c.switch_thumb = p.text;
        c.slider_bar = p.accent;
        c.slider_thumb = p.text;
        c.tab_bar = p.sidebar;
        c.tab = p.sidebar;
        c.tab_active = p.selected;
        c.tab_foreground = p.text_muted;
        c.tab_active_foreground = p.text;
        c.sidebar = p.sidebar;
        c.sidebar_foreground = p.text;
        c.sidebar_border = p.border;
        c.skeleton = p.input;
        t.font_size = gpui::px(font_size);
        t.font_family = ui_font.clone();
        t.mono_font_family = mono_font.clone();
        t.radius = gpui::px(4.);
        t.radius_lg = gpui::px(8.);
        t.shadow = true;
    });
}

/// Watch the theme file; reapply on change. Writes the template once so the
/// user has something to edit.
pub fn watch(data_dir: PathBuf, cx: &mut App) {
    let path = theme_path(&data_dir);
    if !path.exists() {
        let _ = std::fs::write(&path, Pal::template());
    }
    let (tx, rx) = async_channel::unbounded::<()>();
    let watch_path = path.clone();
    let watcher = {
        use notify::Watcher;
        let mut w = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && ev.paths.iter().any(|p| p.file_name() == watch_path.file_name())
            {
                let _ = tx.try_send(());
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                log::warn!("theme watch: {e}");
                return;
            }
        };
        if let Err(e) = w.watch(&data_dir, notify::RecursiveMode::NonRecursive) {
            log::warn!("theme watch: {e}");
            return;
        }
        w
    };
    cx.spawn(async move |cx| {
        let _keep = watcher;
        while rx.recv().await.is_ok() {
            // Editors write in bursts: settle, then drain.
            cx.background_executor().timer(std::time::Duration::from_millis(150)).await;
            while rx.try_recv().is_ok() {}
            let p = load(&data_dir);
            let _ = cx.update(|cx| {
                apply(p, cx);
                cx.refresh_windows();
            });
            log::info!("theme reloaded");
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_hex() {
        assert!(hex("#1e1e2e").is_some());
        assert!(hex("#1e1e2e80").unwrap().a < 0.6);
        assert!(hex("#fff").is_some());
        assert!(hex("nope").is_none());
    }
    #[test]
    fn template_round_trips() {
        let f: ThemeFile = toml::from_str(&Pal::template()).unwrap();
        let p = Pal::from_file(&f.colors);
        assert_eq!(p.chat, Pal::default().chat);
    }
    #[test]
    fn partial_file_keeps_defaults() {
        let f: ThemeFile = toml::from_str("[colors]\nchat = \"#000000\"\n").unwrap();
        let p = Pal::from_file(&f.colors);
        assert_eq!(p.chat, hex("#000000").unwrap());
        assert_eq!(p.rail, Pal::default().rail);
    }
}

const UI_FONTS: &[&str] = &["Inter", "Noto Sans", "Adwaita Sans", "Cantarell", "IBM Plex Sans", "Ubuntu", "DejaVu Sans", "Droid Sans", "Liberation Sans"];
const MONO_FONTS: &[&str] = &["JetBrains Mono", "JetBrainsMono Nerd Font", "Fira Code", "Noto Sans Mono", "Adwaita Mono", "DejaVu Sans Mono", "Droid Sans Mono", "Inconsolata", "Liberation Mono"];

struct FontChoice(gpui::SharedString, gpui::SharedString);
impl gpui::Global for FontChoice {}

/// (ui, mono): the configured families, else the first installed from the
/// lists above (looked up once).
fn fonts(cx: &mut App) -> (gpui::SharedString, gpui::SharedString) {
    let s = cx.global::<crate::settings::UiSettings>();
    let (want_ui, want_mono) = (s.font_family.clone(), s.mono_font_family.clone());
    if !cx.has_global::<FontChoice>() {
        let names: std::collections::HashSet<String> = cx.text_system().all_font_names().into_iter().collect();
        let pick = |list: &[&str], fallback: &str| -> gpui::SharedString { list.iter().find(|f| names.contains(**f)).copied().unwrap_or(fallback).to_owned().into() };
        let choice = FontChoice(pick(UI_FONTS, ".SystemUIFont"), pick(MONO_FONTS, "monospace"));
        log::debug!("fonts: {} families known", names.len());
        log::info!("fonts: ui {:?}, mono {:?}", choice.0, choice.1);
        cx.set_global(choice);
    }
    let c = cx.global::<FontChoice>();
    (
        if want_ui.is_empty() { c.0.clone() } else { want_ui.into() },
        if want_mono.is_empty() { c.1.clone() } else { want_mono.into() },
    )
}
