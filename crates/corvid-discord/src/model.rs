//! Discord data model: what the gateway and REST API send, trimmed to what
//! corvid renders. Every type deserializes leniently (unknown fields ignored,
//! missing fields default) because Discord adds and drops fields freely.
//!
//! This file is the shared contract between corvid-discord (fills it),
//! corvid-native (renders it) and corvid-voice. Add fields freely; renaming
//! or removing one is an API change for all three.
// SPDX-License-Identifier: MIT

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// A snowflake. Discord sends them as strings; corvid keeps them as u64.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Id(pub u64);

/// Discord epoch (2015-01-01) in Unix milliseconds.
pub const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

impl Id {
    /// Creation time, Unix milliseconds.
    pub fn timestamp_ms(self) -> u64 {
        (self.0 >> 22) + DISCORD_EPOCH_MS
    }
    /// The smallest snowflake created at `unix_ms` (for "messages after time").
    pub fn from_timestamp_ms(unix_ms: u64) -> Self {
        Id(unix_ms.saturating_sub(DISCORD_EPOCH_MS) << 22)
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::str::FromStr for Id {
    type Err = std::num::ParseIntError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Id)
    }
}
impl Serialize for Id {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0.to_string())
    }
}
impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Id;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a snowflake (string or integer)")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Id, E> {
                v.parse().map(Id).map_err(E::custom)
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Id, E> {
                Ok(Id(v))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Id, E> {
                u64::try_from(v).map(Id).map_err(E::custom)
            }
        }
        d.deserialize_any(V)
    }
}

/// Permission bit sets arrive as decimal strings.
pub mod perm_str {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum P {
            S(String),
            N(u64),
        }
        Ok(match P::deserialize(d)? {
            P::S(s) => s.parse().unwrap_or(0),
            P::N(n) => n,
        })
    }
}

/// Permission bits corvid checks (subset of Discord's).
pub mod perms {
    pub const CREATE_INSTANT_INVITE: u64 = 1 << 0;
    pub const KICK_MEMBERS: u64 = 1 << 1;
    pub const BAN_MEMBERS: u64 = 1 << 2;
    pub const ADMINISTRATOR: u64 = 1 << 3;
    pub const MANAGE_CHANNELS: u64 = 1 << 4;
    pub const MANAGE_GUILD: u64 = 1 << 5;
    pub const ADD_REACTIONS: u64 = 1 << 6;
    pub const VIEW_CHANNEL: u64 = 1 << 10;
    pub const SEND_MESSAGES: u64 = 1 << 11;
    pub const MANAGE_MESSAGES: u64 = 1 << 13;
    pub const EMBED_LINKS: u64 = 1 << 14;
    pub const ATTACH_FILES: u64 = 1 << 15;
    pub const READ_MESSAGE_HISTORY: u64 = 1 << 16;
    pub const MENTION_EVERYONE: u64 = 1 << 17;
    pub const USE_EXTERNAL_EMOJIS: u64 = 1 << 18;
    pub const CONNECT: u64 = 1 << 20;
    pub const SPEAK: u64 = 1 << 21;
    pub const MUTE_MEMBERS: u64 = 1 << 22;
    pub const DEAFEN_MEMBERS: u64 = 1 << 23;
    pub const MOVE_MEMBERS: u64 = 1 << 24;
    pub const USE_VAD: u64 = 1 << 25;
    pub const STREAM: u64 = 1 << 9;
    pub const SEND_MESSAGES_IN_THREADS: u64 = 1 << 38;
    pub const USE_EXTERNAL_STICKERS: u64 = 1 << 37;
    pub const ALL: u64 = u64::MAX;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct User {
    pub id: Id,
    pub username: String,
    pub global_name: Option<String>,
    /// "0" for migrated usernames.
    pub discriminator: Option<String>,
    pub avatar: Option<String>,
    pub bot: bool,
    pub system: bool,
    pub banner: Option<String>,
    pub accent_color: Option<u32>,
    pub public_flags: u64,
    /// Nitro tier: 0 none, 1 classic, 2 nitro, 3 basic. Only set for "me".
    pub premium_type: Option<u8>,
}

impl User {
    /// Global display name, else username.
    pub fn display_name(&self) -> &str {
        self.global_name.as_deref().filter(|s| !s.is_empty()).unwrap_or(&self.username)
    }
    /// CDN avatar URL (`size` a power of two, 16..=4096); default avatar if none.
    pub fn avatar_url(&self, size: u32) -> String {
        match &self.avatar {
            Some(h) => {
                let ext = if h.starts_with("a_") { "gif" } else { "webp" };
                format!("https://cdn.discordapp.com/avatars/{}/{h}.{ext}?size={size}", self.id)
            }
            None => {
                let idx = match self.discriminator.as_deref() {
                    Some(d) if d != "0" => d.parse::<u64>().unwrap_or(0) % 5,
                    _ => (self.id.0 >> 22) % 6,
                };
                format!("https://cdn.discordapp.com/embed/avatars/{idx}.png")
            }
        }
    }
}

/// Guild member. `user` is often absent in partial members (message.member);
/// the store keys members by user id and fills `user_id`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Member {
    pub user: Option<User>,
    #[serde(skip)]
    pub user_id: Id,
    pub nick: Option<String>,
    pub avatar: Option<String>,
    pub roles: Vec<Id>,
    pub joined_at: Option<String>,
    pub premium_since: Option<String>,
    pub communication_disabled_until: Option<String>,
    pub pending: bool,
    pub deaf: bool,
    pub mute: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Role {
    pub id: Id,
    pub name: String,
    /// 0 = no color.
    pub color: u32,
    pub hoist: bool,
    pub position: i32,
    #[serde(with = "perm_str")]
    pub permissions: u64,
    pub managed: bool,
    pub mentionable: bool,
    pub icon: Option<String>,
    pub unicode_emoji: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChannelKind {
    #[default]
    Text,
    Dm,
    Voice,
    GroupDm,
    Category,
    Announcement,
    AnnouncementThread,
    PublicThread,
    PrivateThread,
    Stage,
    Directory,
    Forum,
    Media,
    Unknown(u8),
}

impl ChannelKind {
    pub fn from_u8(n: u8) -> Self {
        use ChannelKind::*;
        match n {
            0 => Text,
            1 => Dm,
            2 => Voice,
            3 => GroupDm,
            4 => Category,
            5 => Announcement,
            10 => AnnouncementThread,
            11 => PublicThread,
            12 => PrivateThread,
            13 => Stage,
            14 => Directory,
            15 => Forum,
            16 => Media,
            n => Unknown(n),
        }
    }
    pub fn as_u8(self) -> u8 {
        use ChannelKind::*;
        match self {
            Text => 0,
            Dm => 1,
            Voice => 2,
            GroupDm => 3,
            Category => 4,
            Announcement => 5,
            AnnouncementThread => 10,
            PublicThread => 11,
            PrivateThread => 12,
            Stage => 13,
            Directory => 14,
            Forum => 15,
            Media => 16,
            Unknown(n) => n,
        }
    }
    pub fn is_thread(self) -> bool {
        matches!(self, Self::AnnouncementThread | Self::PublicThread | Self::PrivateThread)
    }
    pub fn is_voice(self) -> bool {
        matches!(self, Self::Voice | Self::Stage)
    }
    pub fn is_private(self) -> bool {
        matches!(self, Self::Dm | Self::GroupDm)
    }
    /// Has a message timeline (voice channels have text chat too).
    pub fn has_messages(self) -> bool {
        !matches!(self, Self::Category | Self::Directory | Self::Forum | Self::Media)
    }
}

impl Serialize for ChannelKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(self.as_u8())
    }
}
impl<'de> Deserialize<'de> for ChannelKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::from_u8(u8::deserialize(d)?))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Overwrite {
    pub id: Id,
    /// 0 role, 1 member.
    #[serde(rename = "type")]
    pub kind: u8,
    #[serde(with = "perm_str")]
    pub allow: u64,
    #[serde(with = "perm_str")]
    pub deny: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThreadMetadata {
    pub archived: bool,
    pub locked: bool,
    pub auto_archive_duration: u32,
    pub archive_timestamp: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Channel {
    pub id: Id,
    #[serde(rename = "type")]
    pub kind: ChannelKind,
    pub guild_id: Option<Id>,
    pub name: Option<String>,
    pub topic: Option<String>,
    pub position: i32,
    pub parent_id: Option<Id>,
    pub nsfw: bool,
    pub last_message_id: Option<Id>,
    pub last_pin_timestamp: Option<String>,
    pub permission_overwrites: Vec<Overwrite>,
    pub rate_limit_per_user: u32,
    pub bitrate: Option<u32>,
    pub user_limit: Option<u32>,
    /// DMs / group DMs: the other participants. Gateway READY sends
    /// `recipient_ids`; REST sends `recipients` (users) — the store fills
    /// both into this list and puts the users in its user cache.
    pub recipient_ids: Vec<Id>,
    pub icon: Option<String>,
    pub owner_id: Option<Id>,
    pub thread_metadata: Option<ThreadMetadata>,
    pub message_count: Option<u32>,
    pub member_count: Option<u32>,
    pub flags: u64,
    /// Forum / media channels: the tags posts can carry.
    pub available_tags: Vec<ForumTag>,
    /// Forum posts: the tags applied to this post.
    pub applied_tags: Vec<Id>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ForumTag {
    pub id: Id,
    pub name: String,
    pub emoji_id: Option<Id>,
    pub emoji_name: Option<String>,
    pub moderated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Emoji {
    /// None for unicode emoji.
    pub id: Option<Id>,
    /// Unicode emoji: the emoji itself. Custom: its name.
    pub name: Option<String>,
    pub animated: bool,
    pub available: Option<bool>,
    pub roles: Vec<Id>,
    pub require_colons: Option<bool>,
}

impl Emoji {
    pub fn url(&self, size: u32) -> Option<String> {
        let id = self.id?;
        let ext = if self.animated { "gif" } else { "webp" };
        Some(format!("https://cdn.discordapp.com/emojis/{id}.{ext}?size={size}&quality=lossless"))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sticker {
    pub id: Id,
    pub name: String,
    /// 1 PNG, 2 APNG, 3 Lottie, 4 GIF.
    pub format_type: u8,
    pub guild_id: Option<Id>,
    pub description: Option<String>,
    pub available: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StickerItem {
    pub id: Id,
    pub name: String,
    pub format_type: u8,
}

impl StickerItem {
    pub fn url(&self) -> String {
        match self.format_type {
            4 => format!("https://media.discordapp.net/stickers/{}.gif", self.id),
            3 => format!("https://cdn.discordapp.com/stickers/{}.json", self.id),
            _ => format!("https://media.discordapp.net/stickers/{}.png?size=320", self.id),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Guild {
    pub id: Id,
    pub name: String,
    pub icon: Option<String>,
    pub banner: Option<String>,
    pub owner_id: Id,
    pub roles: Vec<Role>,
    pub emojis: Vec<Emoji>,
    pub stickers: Vec<Sticker>,
    pub features: Vec<String>,
    pub member_count: Option<u32>,
    pub unavailable: bool,
    pub description: Option<String>,
    pub premium_tier: u8,
    pub system_channel_id: Option<Id>,
    pub rules_channel_id: Option<Id>,
    pub afk_channel_id: Option<Id>,
    /// 0 all messages, 1 only mentions (server default for members).
    pub default_message_notifications: u8,
}

impl Guild {
    pub fn icon_url(&self, size: u32) -> Option<String> {
        let h = self.icon.as_ref()?;
        let ext = if h.starts_with("a_") { "gif" } else { "webp" };
        Some(format!("https://cdn.discordapp.com/icons/{}/{h}.{ext}?size={size}", self.id))
    }
    /// "Corvid Testing Server" -> "CTS" for icon-less guilds.
    pub fn acronym(&self) -> String {
        self.name.split_whitespace().filter_map(|w| w.chars().next()).take(5).collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Attachment {
    pub id: Id,
    pub filename: String,
    pub description: Option<String>,
    pub content_type: Option<String>,
    pub size: u64,
    pub url: String,
    pub proxy_url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Voice messages.
    pub duration_secs: Option<f64>,
    pub waveform: Option<String>,
    pub flags: u64,
}

impl Attachment {
    pub fn is_image(&self) -> bool {
        self.content_type.as_deref().is_some_and(|c| c.starts_with("image/"))
    }
    pub fn is_video(&self) -> bool {
        self.content_type.as_deref().is_some_and(|c| c.starts_with("video/"))
    }
    pub fn is_audio(&self) -> bool {
        self.content_type.as_deref().is_some_and(|c| c.starts_with("audio/"))
    }
    pub fn is_spoiler(&self) -> bool {
        self.filename.starts_with("SPOILER_") || self.flags & (1 << 3) != 0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EmbedMedia {
    pub url: String,
    pub proxy_url: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EmbedAuthor {
    pub name: String,
    pub url: Option<String>,
    pub icon_url: Option<String>,
    pub proxy_icon_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EmbedFooter {
    pub text: String,
    pub icon_url: Option<String>,
    pub proxy_icon_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EmbedField {
    pub name: String,
    pub value: String,
    pub inline: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EmbedProvider {
    pub name: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Embed {
    /// "rich", "image", "video", "gifv", "article", "link", ...
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub timestamp: Option<String>,
    pub color: Option<u32>,
    pub footer: Option<EmbedFooter>,
    pub image: Option<EmbedMedia>,
    pub thumbnail: Option<EmbedMedia>,
    pub video: Option<EmbedMedia>,
    pub provider: Option<EmbedProvider>,
    pub author: Option<EmbedAuthor>,
    pub fields: Vec<EmbedField>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Reaction {
    pub emoji: Emoji,
    pub count: u32,
    pub me: bool,
    pub me_burst: bool,
    pub burst_colors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MessageReference {
    /// 0 reply (default), 1 forward.
    #[serde(rename = "type")]
    pub kind: u8,
    pub message_id: Option<Id>,
    pub channel_id: Option<Id>,
    pub guild_id: Option<Id>,
}

/// Forwarded message content (message_snapshots[].message).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MessageSnapshot {
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub sticker_items: Vec<StickerItem>,
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MessageSnapshotWrap {
    pub message: MessageSnapshot,
}

/// corvid-only state kept on a message (never sent to Discord).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LocalMeta {
    /// MessageLogger: when the delete arrived (Unix ms). The message stays
    /// in the store, the UI tints it.
    pub deleted_at: Option<i64>,
    /// MessageLogger: earlier versions, oldest first: (content, edited at Unix ms).
    pub edits: Vec<(String, i64)>,
    /// Sent by us and not yet confirmed by the gateway (pending/failed sends).
    pub pending: bool,
    pub failed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Message {
    pub id: Id,
    pub channel_id: Id,
    pub guild_id: Option<Id>,
    pub author: User,
    /// Present on guild messages from the gateway (no `user` inside).
    pub member: Option<Member>,
    pub content: String,
    /// ISO 8601.
    pub timestamp: String,
    pub edited_timestamp: Option<String>,
    pub tts: bool,
    pub mention_everyone: bool,
    pub mentions: Vec<User>,
    pub mention_roles: Vec<Id>,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub reactions: Vec<Reaction>,
    pub nonce: Option<serde_json::Value>,
    pub pinned: bool,
    pub webhook_id: Option<Id>,
    /// 0 default, 19 reply, 7 member join, 6 pin, ... (Discord MessageType).
    #[serde(rename = "type")]
    pub kind: u8,
    pub flags: u64,
    pub message_reference: Option<MessageReference>,
    pub referenced_message: Option<Box<Message>>,
    pub message_snapshots: Vec<MessageSnapshotWrap>,
    pub sticker_items: Vec<StickerItem>,
    pub thread: Option<Box<Channel>>,
    #[serde(skip)]
    pub local: LocalMeta,
}

impl Message {
    /// Unix ms from the snowflake (cheaper and more reliable than parsing).
    pub fn created_ms(&self) -> u64 {
        self.id.timestamp_ms()
    }
    pub fn is_system(&self) -> bool {
        !matches!(self.kind, 0 | 19 | 20 | 23)
    }
    pub fn mentions_user(&self, user: Id) -> bool {
        self.mention_everyone || self.mentions.iter().any(|u| u.id == user)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Online,
    Idle,
    Dnd,
    Invisible,
    #[default]
    #[serde(other)]
    Offline,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Activity {
    pub name: String,
    /// 0 playing, 1 streaming, 2 listening, 3 watching, 4 custom, 5 competing.
    #[serde(rename = "type")]
    pub kind: u8,
    pub state: Option<String>,
    pub details: Option<String>,
    pub emoji: Option<Emoji>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Presence {
    pub status: Status,
    pub activities: Vec<Activity>,
}

impl Presence {
    /// Custom status text (activity type 4).
    pub fn custom_status(&self) -> Option<&str> {
        self.activities.iter().find(|a| a.kind == 4).and_then(|a| a.state.as_deref())
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadState {
    pub last_message_id: Option<Id>,
    pub mention_count: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VoiceState {
    pub guild_id: Option<Id>,
    pub channel_id: Option<Id>,
    pub user_id: Id,
    pub session_id: String,
    pub deaf: bool,
    pub mute: bool,
    pub self_deaf: bool,
    pub self_mute: bool,
    pub self_video: bool,
    pub self_stream: Option<bool>,
    pub suppress: bool,
}

/// A DM / group DM call (CALL_CREATE / CALL_UPDATE). Who is in it lives in
/// `Store::voice_states` under the channel id, like any DM voice state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Call {
    pub channel_id: Id,
    /// The call's system message; its snowflake dates the call's start.
    pub message_id: Option<Id>,
    pub region: Option<String>,
    /// Users being rung right now.
    pub ringing: Vec<Id>,
    /// The call's voice server is down (Discord is moving it).
    pub unavailable: bool,
}

impl Call {
    /// When the call started (Unix ms), from its system message.
    pub fn started_ms(&self) -> Option<u64> {
        self.message_id.map(|m| m.timestamp_ms())
    }

    pub fn is_ringing(&self, user: Id) -> bool {
        self.ringing.contains(&user)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RelationshipKind {
    #[default]
    None,
    Friend,
    Blocked,
    Incoming,
    Outgoing,
    Implicit,
}

impl RelationshipKind {
    pub fn from_u8(n: u8) -> Self {
        match n {
            1 => Self::Friend,
            2 => Self::Blocked,
            3 => Self::Incoming,
            4 => Self::Outgoing,
            5 => Self::Implicit,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Relationship {
    pub user_id: Id,
    pub kind: RelationshipKind,
    pub nickname: Option<String>,
}

/// A folder in the guild rail (from the user's settings). `id: None` and a
/// single guild = a guild outside any folder.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GuildFolder {
    pub id: Option<i64>,
    pub name: Option<String>,
    pub color: Option<u32>,
    pub guild_ids: Vec<Id>,
}

/// Per-guild / per-channel notification + mute settings (user_guild_settings).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GuildNotifySettings {
    pub muted: bool,
    /// 0 all messages, 1 only mentions, 2 nothing, 3 inherit.
    pub message_notifications: u8,
    pub suppress_everyone: bool,
    pub suppress_roles: bool,
    pub muted_channels: std::collections::HashSet<Id>,
    /// Collapsed categories in the channel list.
    pub collapsed_channels: std::collections::HashSet<Id>,
    /// Per-channel notification level overrides (0 all, 1 mentions, 2 nothing;
    /// 3 = inherit is not stored).
    pub channel_notifications: std::collections::HashMap<Id, u8>,
}

/// Everything needed to open a voice connection, from VOICE_STATE_UPDATE
/// (our session id) + VOICE_SERVER_UPDATE (endpoint, token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceConnectInfo {
    /// Without scheme, e.g. "c-fra01-1234.discord.media:443".
    pub endpoint: String,
    pub token: String,
    pub session_id: String,
    /// Guild id, or the channel id for DM/group calls ("server_id").
    pub server_id: Id,
    pub channel_id: Id,
    pub user_id: Id,
}
