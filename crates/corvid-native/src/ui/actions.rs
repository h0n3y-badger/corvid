//! Global actions + key bindings (Discord's shortcuts).
// SPDX-License-Identifier: MIT

use gpui::{actions, App, KeyBinding};

actions!(
    corvid,
    [
        QuickSwitcher,
        PrevChannel,
        NextChannel,
        PrevUnread,
        NextUnread,
        ToggleMute,
        ToggleDeafen,
        OpenSettings,
        ChatPageUp,
        ChatPageDown,
        CloseOverlay,
        MarkRead,
        JumpToPresent,
        ToggleMemberList,
        FocusComposer,
        CopySelection,
        ToggleDebugPanel,
        Quit,
    ]
);

pub fn bind(cx: &mut App) {
    macro_rules! both {
        ($($k:literal => $a:expr),* $(,)?) => {
            // The text inputs bind some of these themselves (page keys,
            // shift-alt-up/down = add cursor); ours win inside them too.
            cx.bind_keys([$(KeyBinding::new($k, $a, None), KeyBinding::new($k, $a, Some("Input"))),*]);
        };
    }
    both! {
        "ctrl-k" => QuickSwitcher,
        "alt-up" => PrevChannel,
        "alt-down" => NextChannel,
        "alt-shift-up" => PrevUnread,
        "alt-shift-down" => NextUnread,
        "ctrl-shift-m" => ToggleMute,
        "ctrl-shift-d" => ToggleDeafen,
        "ctrl-," => OpenSettings,
        "pageup" => ChatPageUp,
        "pagedown" => ChatPageDown,
        "shift-escape" => MarkRead,
        "ctrl-q" => Quit,
        "ctrl-u" => ToggleMemberList,
        "f12" => ToggleDebugPanel,
    }
    // Selected message text (the text inputs keep their own Ctrl+C; chat
    // intercepts that one while a message selection exists).
    cx.bind_keys([KeyBinding::new("ctrl-c", CopySelection, Some("Corvid"))]);
}
