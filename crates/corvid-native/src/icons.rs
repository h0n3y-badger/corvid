//! Icon paths (assets/icons) and a helper to draw one.
// SPDX-License-Identifier: MIT

use gpui::{prelude::*, px, svg, AnyElement, Hsla};

macro_rules! icons {
    ($($name:ident = $file:literal),* $(,)?) => {
        $(pub const $name: &str = concat!("icons/", $file, ".svg");)*
        #[allow(dead_code)]
        pub const ALL: &[&str] = &[$($name),*];
    };
}

icons! {
    HASH = "hash", VOLUME = "volume-2", MIC = "mic", MIC_OFF = "mic-off", HEADPHONES = "headphones",
    HEADPHONES_OFF = "headphone-off", PHONE = "phone", PHONE_OFF = "phone-off", REPLY = "reply",
    PENCIL = "pencil", TRASH = "trash", PIN = "pin", USERS = "users", MESSAGE = "message-square",
    MESSAGE_CIRCLE = "message-circle", PAPERCLIP = "paperclip", DOWNLOAD = "download", VIDEO = "video",
    LOCK = "lock", MEGAPHONE = "megaphone", MESSAGES = "messages-square", AT = "at-sign",
    STICKER = "sticker", GIFT = "gift", CIRCLE_PLUS = "circle-plus", SCREEN_SHARE = "screen-share",
    SIGNAL = "signal", LINK = "link", CLIPBOARD = "clipboard", IMAGE = "image", FILE_TEXT = "file-text",
    UPLOAD = "upload", HOUSE = "house", BELL = "bell", BELL_OFF = "bell-off", SHIELD = "shield",
    KEYBOARD = "keyboard", MONITOR = "monitor", FOLDER = "folder", VOLUME_X = "volume-x",
    ELLIPSIS = "ellipsis", FORWARD = "forward", INBOX = "inbox", HELP = "circle-question-mark",
    SETTINGS = "settings", X = "x", CHECK = "check", CHEVRON_DOWN = "chevron-down",
    CHEVRON_RIGHT = "chevron-right", SEARCH = "search", PLUS = "plus", COPY = "copy",
    EXTERNAL = "external-link", EYE = "eye", EYE_OFF = "eye-off", PLAY = "play", PAUSE = "pause",
    FILE = "file", MUSIC = "music", ALERT = "triangle-alert", CIRCLE_ALERT = "circle-alert",
    INFO = "info", USER = "user", USER_PLUS = "user-plus", LOG_OUT = "log-out", KEY = "key-round",
    LOCK_KEYHOLE = "lock-keyhole", ZOOM_IN = "zoom-in", ZOOM_OUT = "zoom-out", ROTATE = "rotate-cw",
    ARROW_DOWN = "arrow-down", BADGE_CHECK = "badge-check", SMILE = "smile", QR = "qr-code",
    MAIL = "mail", SIGNAL_HIGH = "signal-high", AUDIO = "audio-lines", RADIO = "radio",
}

pub fn icon(path: &'static str, size: f32, color: Hsla) -> AnyElement {
    svg().path(path).size(px(size)).flex_none().text_color(color).into_any_element()
}
