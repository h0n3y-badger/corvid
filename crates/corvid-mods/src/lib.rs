//! corvid's mod layer for the native client. Pure functions over the
//! corvid-discord model: the UI/client call them on the send path and when
//! rendering. Ports of js/plugins/{clearUrls,fakeNitro,anonymiseFileNames}.js.
// SPDX-License-Identifier: MIT

pub mod anonymise;
pub mod clear_urls;
pub mod fake_nitro;
pub mod msglog;

use serde::{Deserialize, Serialize};

/// Mod settings (stored under `native.mods` in corvid's settings.json).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModSettings {
    pub fake_nitro: fake_nitro::Settings,
    pub clear_urls: bool,
    /// Extra query params to strip, comma separated (`*` suffix = prefix).
    pub clear_urls_extra: String,
    pub silent_typing: bool,
    pub anonymise_file_names: Option<anonymise::Method>,
    /// MessageLogger: keep deleted messages and edits.
    pub message_logger: bool,
}

impl Default for ModSettings {
    fn default() -> Self {
        Self {
            fake_nitro: fake_nitro::Settings::default(),
            clear_urls: true,
            clear_urls_extra: String::new(),
            silent_typing: false,
            anonymise_file_names: None,
            message_logger: true,
        }
    }
}
