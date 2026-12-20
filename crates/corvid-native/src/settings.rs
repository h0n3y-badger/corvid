//! UI settings: `<data_dir>/native-settings.toml` (no secrets in here, ever).
// SPDX-License-Identifier: MIT

use gpui::Global;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiSettings {
    /// Message text size, px.
    pub font_size: f32,
    /// Compact message layout (IRC-like, no avatars).
    pub compact: bool,
    pub clock_24h: bool,
    pub show_member_list: bool,
    pub desktop_notifications: bool,
    pub notify_dms: bool,
    pub notify_mentions: bool,
    /// Play a ring sound while a DM call rings us.
    pub ring_sound: bool,
    /// SilentTyping: never send typing indicators.
    pub silent_typing: bool,
    /// MessageLogger: keep deleted messages and edits.
    pub message_logger: bool,
    /// Animate GIF avatars only on hover (Discord's default).
    pub animate_avatars_on_hover: bool,
    pub autoplay_gifs: bool,
    pub voice: VoiceSettings,
    pub recent_emoji: Vec<String>,
    /// Per-user voice volume (user id → 0.0..=2.0).
    pub user_volumes: HashMap<String, f32>,
    /// Guild rail folders the user expanded (folder id).
    pub open_folders: Vec<i64>,
    /// UI and code font families; empty = first installed of a built-in list.
    pub font_family: String,
    pub mono_font_family: String,
    /// FakeNitro: unusable emojis/stickers as links; links shown as emojis.
    pub fake_nitro: corvid_mods::fake_nitro::Settings,
    /// ClearURLs: strip tracking params from links you send.
    pub clear_urls: bool,
    /// Extra params to strip, comma separated (`*` suffix = prefix).
    pub clear_urls_extra: String,
    /// AnonymiseFileNames: rename uploads (None = off).
    pub anonymise_file_names: Option<corvid_mods::anonymise::Method>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VoiceSettings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub input_gain: f32,
    pub output_volume: f32,
    pub vad_threshold_db: f32,
    pub push_to_talk: bool,
    /// GPUI keystroke, e.g. "ctrl-`".
    pub ptt_key: String,
    pub noise_suppression: bool,
    pub echo_cancellation: bool,
    /// Screen share frame rate (15, 30 or 60).
    pub share_fps: u32,
    /// Screen share height (720, 1080; 0 = source resolution).
    pub share_height: u32,
    /// Include the mouse pointer in screen shares.
    pub share_cursor: bool,
    /// PipeWire camera node (None = first camera).
    pub camera: Option<u32>,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        let d = corvid_voice::VoiceConfig::default();
        Self {
            input_device: d.input_device,
            output_device: d.output_device,
            input_gain: d.input_gain,
            output_volume: d.output_volume,
            vad_threshold_db: d.vad_threshold_db,
            push_to_talk: d.push_to_talk,
            ptt_key: "ctrl-`".into(),
            noise_suppression: d.noise_suppression,
            echo_cancellation: d.echo_cancellation,
            share_fps: 30,
            share_height: 1080,
            share_cursor: true,
            camera: None,
        }
    }
}

impl VoiceSettings {
    pub fn to_config(&self) -> corvid_voice::VoiceConfig {
        corvid_voice::VoiceConfig {
            input_device: self.input_device.clone(),
            output_device: self.output_device.clone(),
            input_gain: self.input_gain,
            output_volume: self.output_volume,
            vad_threshold_db: self.vad_threshold_db,
            push_to_talk: self.push_to_talk,
            noise_suppression: self.noise_suppression,
            echo_cancellation: self.echo_cancellation,
        }
    }

    pub fn share_options(&self) -> corvid_voice::VideoOptions {
        corvid_voice::VideoOptions { fps: self.share_fps.clamp(5, 60), max_height: (self.share_height > 0).then_some(self.share_height), bitrate: 0, hardware: true }
    }

    pub fn camera_options(&self) -> corvid_voice::VideoOptions {
        corvid_voice::VideoOptions { fps: 30, max_height: Some(720), bitrate: 2_500_000, hardware: true }
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            font_size: 15.,
            compact: false,
            clock_24h: false,
            show_member_list: true,
            desktop_notifications: true,
            ring_sound: true,
            notify_dms: true,
            notify_mentions: true,
            silent_typing: false,
            message_logger: true,
            animate_avatars_on_hover: true,
            autoplay_gifs: true,
            voice: VoiceSettings::default(),
            recent_emoji: Vec::new(),
            user_volumes: HashMap::new(),
            open_folders: Vec::new(),
            font_family: String::new(),
            mono_font_family: String::new(),
            fake_nitro: Default::default(),
            clear_urls: true,
            clear_urls_extra: String::new(),
            anonymise_file_names: None,
        }
    }
}

impl Global for UiSettings {}

pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("native-settings.toml")
}

impl UiSettings {
    pub fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(settings_path(data_dir))
            .ok()
            .and_then(|s| toml::from_str(&s).map_err(|e| log::warn!("native-settings.toml: {e}")).ok())
            .unwrap_or_default()
    }

    /// Atomic write (tmp + rename), 0600.
    pub fn save(&self, data_dir: &Path) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(s) = toml::to_string_pretty(self) else { return };
        let path = settings_path(data_dir);
        let tmp = path.with_extension("toml.tmp");
        let res = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
            f.write_all(s.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        })();
        if let Err(e) = res {
            log::warn!("saving {}: {e}", path.display());
        }
    }

    pub fn push_recent_emoji(&mut self, e: &str) {
        self.recent_emoji.retain(|x| x != e);
        self.recent_emoji.insert(0, e.to_owned());
        self.recent_emoji.truncate(32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip() {
        let mut s = UiSettings::default();
        s.compact = true;
        s.user_volumes.insert("42".into(), 1.5);
        let t = toml::to_string_pretty(&s).unwrap();
        let back: UiSettings = toml::from_str(&t).unwrap();
        assert_eq!(s, back);
    }
    #[test]
    fn recent_emoji_dedups() {
        let mut s = UiSettings::default();
        s.push_recent_emoji("a");
        s.push_recent_emoji("b");
        s.push_recent_emoji("a");
        assert_eq!(s.recent_emoji, vec!["a", "b"]);
    }
}
