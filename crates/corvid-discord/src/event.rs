//! What the client tells the UI. Events carry ids; read the data from the
//! store. They are hints for redraws, so the UI may coalesce them.
// SPDX-License-Identifier: MIT

use crate::model::{Id, VoiceConnectInfo};

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionState {
    Connecting,
    /// READY handled, store populated.
    Connected,
    /// Lost the socket; resuming or reconnecting (attempt number).
    Reconnecting(u32),
    /// Token rejected (4004) or logged out elsewhere: the UI shows login.
    LoggedOut(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Connection(ConnectionState),
    /// READY or READY_SUPPLEMENTAL processed: redraw everything.
    Ready,
    GuildChanged(Id),
    GuildRemoved(Id),
    /// Channel created/updated (incl. threads).
    ChannelChanged(Id),
    ChannelRemoved(Id),
    /// A channel's message window changed (create/update/delete/load).
    MessagesChanged { channel: Id },
    /// Someone mentioned us (for notifications): channel + message.
    Mentioned { channel: Id, message: Id },
    /// A new message in a channel we aren't muting (desktop notification
    /// candidate; the UI decides based on focus + settings).
    MessageNotify { channel: Id, message: Id },
    TypingChanged { channel: Id },
    ReadStateChanged { channel: Id },
    PresenceChanged { user: Id },
    UserChanged { user: Id },
    MembersChanged { guild: Id },
    MemberListChanged { guild: Id },
    RelationshipsChanged,
    VoiceStatesChanged { server: Id },
    /// A DM / group DM call started, changed (ringing, region) or ended:
    /// read `Store::calls`.
    CallChanged { channel: Id },
    /// Our voice server is ready: hand this to corvid-voice.
    VoiceServer(VoiceConnectInfo),
    /// Go Live stream lifecycle (see `crate::stream`).
    Stream(crate::stream::StreamEvent),
    /// User settings (folders, mutes, status) changed.
    SettingsChanged,
    /// Non-fatal error worth showing (failed send, rate limit, ...).
    Error(String),
}
