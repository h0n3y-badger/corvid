//! In-memory cache of everything the gateway told us. The client task owns
//! the write side; the UI reads it under `Client::store().read()` while
//! rendering (keep those reads short and never hold the guard across an
//! await). Events (`crate::Event`) say what changed.
// SPDX-License-Identifier: MIT

use crate::model::*;
use std::collections::{HashMap, HashSet, VecDeque};

/// Messages kept per channel; older ones are dropped from memory (they can be
/// fetched again) once a channel exceeds this.
pub const MAX_MESSAGES_PER_CHANNEL: usize = 1000;

/// One loaded window of a channel's history, oldest first, contiguous.
#[derive(Debug, Clone, Default)]
pub struct ChannelMessages {
    pub messages: VecDeque<Message>,
    /// False once a fetch returned fewer than requested (start of history).
    pub has_more_before: bool,
    /// The window doesn't reach the newest message (after a jump).
    pub has_more_after: bool,
    /// A fetch for this channel is in flight.
    pub loading: bool,
}

/// One row of a guild's lazy member list (GUILD_MEMBER_LIST_UPDATE).
#[derive(Debug, Clone, PartialEq)]
pub enum MemberListItem {
    /// Role id (hoisted role) or "online"/"offline" pseudo groups.
    Group { id: String, count: u32 },
    Member(Id),
}

#[derive(Debug, Clone, Default)]
pub struct MemberList {
    pub items: Vec<MemberListItem>,
    pub online_count: u32,
    pub member_count: u32,
    /// Discord's list id ("everyone" or a permission hash); a different id
    /// means a different list.
    pub list_id: String,
    /// Rows by absolute index (None = not loaded); `items` is this, compacted.
    pub slots: Vec<Option<MemberListItem>>,
}

/// Visible channel tree of a guild for the sidebar, in Discord's order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChannelTree {
    /// Channels without a category, then each category with its children.
    pub uncategorized: Vec<Id>,
    pub categories: Vec<(Id, Vec<Id>)>,
}

#[derive(Debug, Default)]
pub struct Store {
    /// Logged-in user.
    pub me: User,
    pub guilds: HashMap<Id, Guild>,
    /// Guild rail order from user settings (folders). Guilds missing from
    /// the settings go first, newest join first, as Discord does.
    pub guild_folders: Vec<GuildFolder>,
    pub channels: HashMap<Id, Channel>,
    /// Channel ids per guild (all kinds, threads included).
    pub guild_channels: HashMap<Id, Vec<Id>>,
    /// DM + group DM channel ids.
    pub private_channels: Vec<Id>,
    pub users: HashMap<Id, User>,
    /// guild -> user -> member.
    pub members: HashMap<Id, HashMap<Id, Member>>,
    pub member_lists: HashMap<Id, MemberList>,
    pub messages: HashMap<Id, ChannelMessages>,
    pub read_states: HashMap<Id, ReadState>,
    pub presences: HashMap<Id, Presence>,
    /// guild (or DM channel id for calls) -> user -> state.
    pub voice_states: HashMap<Id, HashMap<Id, VoiceState>>,
    /// DM / group DM calls by channel (CALL_CREATE .. CALL_DELETE).
    pub calls: HashMap<Id, Call>,
    pub relationships: HashMap<Id, Relationship>,
    pub guild_settings: HashMap<Id, GuildNotifySettings>,
    /// channel -> user -> typing started (Unix ms). Expire after 10 s.
    pub typing: HashMap<Id, HashMap<Id, u64>>,
    /// Our gateway session id (needed for voice).
    pub session_id: Option<String>,
    /// Our own current status.
    pub status: Status,
    /// Ids the message logger kept although Discord deleted them.
    pub logged_deletes: HashSet<Id>,
    /// Our custom status text (user settings).
    pub custom_status: Option<String>,
    /// READY processed at least once.
    pub ready: bool,
}

impl Store {
    /// Guild rail in display order: folders expanded to (folder, guild ids).
    pub fn guild_rail(&self) -> Vec<GuildFolder> {
        let mut placed: HashSet<Id> = HashSet::new();
        let mut out = Vec::new();
        let mut rest: Vec<&Guild> =
            self.guilds.values().filter(|g| !self.guild_folders.iter().any(|f| f.guild_ids.contains(&g.id))).collect();
        rest.sort_by_key(|g| std::cmp::Reverse(g.id));
        for g in rest {
            placed.insert(g.id);
            out.push(GuildFolder { id: None, name: None, color: None, guild_ids: vec![g.id] });
        }
        for f in &self.guild_folders {
            let ids: Vec<Id> =
                f.guild_ids.iter().copied().filter(|id| self.guilds.contains_key(id) && placed.insert(*id)).collect();
            if !ids.is_empty() {
                out.push(GuildFolder { guild_ids: ids, ..f.clone() });
            }
        }
        out
    }

    /// Effective permissions of `user` in `channel` (guild channels; DMs get ALL).
    pub fn permissions(&self, user: Id, channel: Id) -> u64 {
        crate::perms::channel_permissions(self, user, channel)
    }

    pub fn can_view(&self, channel: Id) -> bool {
        self.permissions(self.me.id, channel) & perms::VIEW_CHANNEL != 0
    }

    /// Sidebar tree of the channels we can see, sorted like Discord.
    pub fn channel_tree(&self, guild: Id) -> ChannelTree {
        crate::perms::channel_tree(self, guild)
    }

    /// DMs sorted by last activity, newest first.
    pub fn private_channels_sorted(&self) -> Vec<Id> {
        let mut v = self.private_channels.clone();
        v.sort_by_key(|id| {
            std::cmp::Reverse(self.channels.get(id).and_then(|c| c.last_message_id).unwrap_or(*id))
        });
        v
    }

    /// Name shown for a user: guild nick > global name > username.
    pub fn display_name(&self, guild: Option<Id>, user: Id) -> String {
        if let Some(g) = guild
            && let Some(nick) = self.members.get(&g).and_then(|m| m.get(&user)).and_then(|m| m.nick.clone())
        {
            return nick;
        }
        if let Some(r) = self.relationships.get(&user).and_then(|r| r.nickname.clone()) {
            return r;
        }
        self.users.get(&user).map(|u| u.display_name().to_owned()).unwrap_or_else(|| user.to_string())
    }

    /// Color of the highest colored role, if any.
    pub fn member_color(&self, guild: Id, user: Id) -> Option<u32> {
        let m = self.members.get(&guild)?.get(&user)?;
        let g = self.guilds.get(&guild)?;
        g.roles
            .iter()
            .filter(|r| r.color != 0 && m.roles.contains(&r.id))
            .max_by_key(|r| (r.position, std::cmp::Reverse(r.id)))
            .map(|r| r.color)
    }

    /// Display name of a channel (DMs: the recipients' names).
    pub fn channel_name(&self, channel: Id) -> String {
        let Some(c) = self.channels.get(&channel) else { return channel.to_string() };
        if let Some(n) = c.name.as_ref().filter(|n| !n.is_empty()) {
            return n.clone();
        }
        let names: Vec<String> = c.recipient_ids.iter().map(|u| self.display_name(None, *u)).collect();
        if names.is_empty() { "Unnamed".into() } else { names.join(", ") }
    }

    /// Unread: newer messages than our read marker (muted channels count
    /// as read for the UI's bold state, not for mentions).
    pub fn is_unread(&self, channel: Id) -> bool {
        let Some(c) = self.channels.get(&channel) else { return false };
        let Some(last) = c.last_message_id else { return false };
        match self.read_states.get(&channel).and_then(|r| r.last_message_id) {
            Some(read) => last > read,
            None => c.kind.is_private() || c.kind.is_thread(),
        }
    }

    pub fn mention_count(&self, channel: Id) -> u32 {
        self.read_states.get(&channel).map(|r| r.mention_count).unwrap_or(0)
    }

    pub fn is_channel_muted(&self, channel: Id) -> bool {
        let Some(c) = self.channels.get(&channel) else { return false };
        let key = c.guild_id.unwrap_or(Id(0));
        let Some(s) = self.guild_settings.get(&key) else { return false };
        s.muted_channels.contains(&channel) || c.parent_id.is_some_and(|p| s.muted_channels.contains(&p))
    }

    pub fn guild_unread(&self, guild: Id) -> bool {
        if self.guild_settings.get(&guild).is_some_and(|s| s.muted) {
            return false;
        }
        self.guild_channels.get(&guild).is_some_and(|chs| {
            chs.iter().any(|c| {
                self.channels.get(c).is_some_and(|ch| ch.kind.has_messages() && !ch.kind.is_thread())
                    && !self.is_channel_muted(*c)
                    && self.is_unread(*c)
                    && self.can_view(*c)
            })
        })
    }

    pub fn guild_mentions(&self, guild: Id) -> u32 {
        self.guild_channels
            .get(&guild)
            .map(|chs| chs.iter().map(|c| self.mention_count(*c)).sum())
            .unwrap_or(0)
    }

    /// Users typing in a channel right now (excluding us).
    pub fn typing_users(&self, channel: Id, now_ms: u64) -> Vec<Id> {
        self.typing
            .get(&channel)
            .map(|m| {
                m.iter().filter(|(u, t)| **u != self.me.id && now_ms.saturating_sub(**t) < 10_000).map(|(u, _)| *u).collect()
            })
            .unwrap_or_default()
    }

    /// Voice channel participants.
    pub fn voice_members(&self, channel: Id) -> Vec<&VoiceState> {
        let key = self.channels.get(&channel).and_then(|c| c.guild_id).unwrap_or(channel);
        self.voice_states
            .get(&key)
            .map(|m| m.values().filter(|v| v.channel_id == Some(channel)).collect())
            .unwrap_or_default()
    }

    /// Our own voice state, if we are in a call anywhere.
    pub fn my_voice_state(&self) -> Option<&VoiceState> {
        self.voice_states.values().find_map(|m| m.get(&self.me.id)).filter(|v| v.channel_id.is_some())
    }

    /// The ongoing DM / group DM call in `channel`: Discord's call object
    /// with at least one participant or someone being rung.
    pub fn call(&self, channel: Id) -> Option<&Call> {
        self.calls.get(&channel).filter(|c| !c.ringing.is_empty() || !self.voice_members(channel).is_empty())
    }

    /// Calls ringing us that we are not in (incoming calls), oldest first.
    pub fn incoming_calls(&self) -> Vec<Id> {
        let me = self.me.id;
        let mine = self.my_voice_state().and_then(|v| v.channel_id);
        let mut v: Vec<Id> = self.calls.values().filter(|c| c.is_ringing(me) && mine != Some(c.channel_id)).map(|c| c.channel_id).collect();
        v.sort();
        v
    }

    /// Custom emoji usable by us: (guild, emoji). Without Nitro only the
    /// current guild's are "real"; the FakeNitro path handles the rest.
    pub fn all_custom_emojis(&self) -> Vec<(Id, &Emoji)> {
        let mut v: Vec<(Id, &Emoji)> =
            self.guilds.values().flat_map(|g| g.emojis.iter().map(move |e| (g.id, e))).collect();
        v.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        v
    }

    pub fn has_nitro(&self) -> bool {
        self.me.premium_type.unwrap_or(0) > 0
    }
}

impl Store {
    /// Non-archived threads under `parent` that we can see, newest first.
    pub fn active_threads(&self, parent: Id) -> Vec<Id> {
        crate::perms::active_threads(self, parent)
    }
}
