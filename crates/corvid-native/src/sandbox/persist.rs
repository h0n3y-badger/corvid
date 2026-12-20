//! Sandbox persistence: the world (guilds, channels, users, members,
//! presences, relationships, read states, settings, voice) plus the
//! server's full history, as one JSON file in the sandbox dir. Restoring
//! gives a READY-like store: no message windows loaded, history on demand.
// SPDX-License-Identifier: MIT

use super::server::{Chatter, Server};
use corvid_discord::model::*;
use corvid_discord::Store;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const VERSION: u32 = 1;
pub const FILE: &str = "sandbox-state.json";

#[derive(Serialize, Deserialize)]
struct PresenceS {
    status: Status,
    activities: Vec<Activity>,
}

#[derive(Serialize, Deserialize)]
struct RelS {
    user: Id,
    kind: u8,
    nickname: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct FolderS {
    id: Option<i64>,
    name: Option<String>,
    color: Option<u32>,
    guilds: Vec<Id>,
}

#[derive(Serialize, Deserialize, Default)]
struct SettingsS {
    muted: bool,
    message_notifications: u8,
    suppress_everyone: bool,
    suppress_roles: bool,
    muted_channels: HashSet<Id>,
    collapsed_channels: HashSet<Id>,
    channel_notifications: HashMap<Id, u8>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    me: User,
    status: Status,
    guilds: Vec<Guild>,
    folders: Vec<FolderS>,
    channels: Vec<Channel>,
    private_channels: Vec<Id>,
    users: Vec<User>,
    /// guild -> (user, member)
    members: Vec<(Id, Vec<(Id, Member)>)>,
    presences: Vec<(Id, PresenceS)>,
    relationships: Vec<RelS>,
    read_states: Vec<(Id, Option<Id>, u32)>,
    settings: Vec<(Id, SettingsS)>,
    voice: Vec<VoiceState>,
    history: Vec<(Id, Vec<Message>)>,
    bios: Vec<(Id, String)>,
    ids: (u64, u64, u64),
    chatter_rate: f64,
    chatter_mention_pct: u32,
    chatter_here_only: bool,
    auto_reply: bool,
    latency_ms: u64,
}

fn rel_u8(k: RelationshipKind) -> u8 {
    match k {
        RelationshipKind::None => 0,
        RelationshipKind::Friend => 1,
        RelationshipKind::Blocked => 2,
        RelationshipKind::Incoming => 3,
        RelationshipKind::Outgoing => 4,
        RelationshipKind::Implicit => 5,
    }
}

pub fn to_json(s: &Store, srv: &Server) -> Vec<u8> {
    let snap = Snapshot {
        version: VERSION,
        me: s.me.clone(),
        status: s.status,
        guilds: s.guilds.values().cloned().collect(),
        folders: s.guild_folders.iter().map(|f| FolderS { id: f.id, name: f.name.clone(), color: f.color, guilds: f.guild_ids.clone() }).collect(),
        channels: s.channels.values().cloned().collect(),
        private_channels: s.private_channels.clone(),
        users: s.users.values().cloned().collect(),
        members: s.members.iter().map(|(g, m)| (*g, m.iter().map(|(u, m)| (*u, m.clone())).collect())).collect(),
        presences: s.presences.iter().map(|(u, p)| (*u, PresenceS { status: p.status, activities: p.activities.clone() })).collect(),
        relationships: s.relationships.values().map(|r| RelS { user: r.user_id, kind: rel_u8(r.kind), nickname: r.nickname.clone() }).collect(),
        read_states: s.read_states.iter().map(|(c, r)| (*c, r.last_message_id, r.mention_count)).collect(),
        settings: s
            .guild_settings
            .iter()
            .map(|(g, x)| {
                (
                    *g,
                    SettingsS {
                        muted: x.muted,
                        message_notifications: x.message_notifications,
                        suppress_everyone: x.suppress_everyone,
                        suppress_roles: x.suppress_roles,
                        muted_channels: x.muted_channels.clone(),
                        collapsed_channels: x.collapsed_channels.clone(),
                        channel_notifications: x.channel_notifications.clone(),
                    },
                )
            })
            .collect(),
        voice: s.voice_states.values().flat_map(|m| m.values().cloned()).filter(|v| v.user_id != s.me.id).collect(),
        history: srv.history.iter().map(|(c, h)| (*c, h.clone())).collect(),
        bios: srv.bios.iter().map(|(u, b)| (*u, b.clone())).collect(),
        ids: srv.ids_state(),
        chatter_rate: srv.chatter.rate,
        chatter_mention_pct: srv.chatter.mention_pct,
        chatter_here_only: srv.chatter.here_only,
        auto_reply: srv.auto_reply,
        latency_ms: srv.latency_ms,
    };
    serde_json::to_vec(&snap).unwrap_or_default()
}

pub fn from_json(bytes: &[u8]) -> Result<(Store, Server), String> {
    let snap: Snapshot = serde_json::from_slice(bytes).map_err(|e| format!("sandbox state: {e}"))?;
    if snap.version != VERSION {
        return Err(format!("sandbox state: version {} (want {VERSION})", snap.version));
    }
    let mut s = Store::default();
    s.me = snap.me;
    s.status = snap.status;
    s.session_id = Some("sandbox-session".into());
    s.ready = true;
    for g in snap.guilds {
        s.guilds.insert(g.id, g);
    }
    s.guild_folders = snap.folders.into_iter().map(|f| GuildFolder { id: f.id, name: f.name, color: f.color, guild_ids: f.guilds }).collect();
    let mut chans = snap.channels;
    chans.sort_by_key(|c| (c.position, c.id));
    for c in chans {
        if let Some(g) = c.guild_id
            && !c.kind.is_private()
        {
            s.guild_channels.entry(g).or_default().push(c.id);
        }
        s.channels.insert(c.id, c);
    }
    s.private_channels = snap.private_channels;
    for u in snap.users {
        s.users.insert(u.id, u);
    }
    for (g, ms) in snap.members {
        let map = s.members.entry(g).or_default();
        for (u, mut m) in ms {
            m.user_id = u;
            map.insert(u, m);
        }
    }
    for (u, p) in snap.presences {
        s.presences.insert(u, Presence { status: p.status, activities: p.activities });
    }
    for r in snap.relationships {
        s.relationships.insert(r.user, Relationship { user_id: r.user, kind: RelationshipKind::from_u8(r.kind), nickname: r.nickname });
    }
    for (c, last, mentions) in snap.read_states {
        s.read_states.insert(c, ReadState { last_message_id: last, mention_count: mentions });
    }
    for (g, x) in snap.settings {
        s.guild_settings.insert(
            g,
            GuildNotifySettings {
                muted: x.muted,
                message_notifications: x.message_notifications,
                suppress_everyone: x.suppress_everyone,
                suppress_roles: x.suppress_roles,
                muted_channels: x.muted_channels,
                collapsed_channels: x.collapsed_channels,
                channel_notifications: x.channel_notifications,
            },
        );
    }
    for v in snap.voice {
        let key = v.guild_id.or(v.channel_id).unwrap_or_default();
        s.voice_states.entry(key).or_default().insert(v.user_id, v);
    }
    let mut srv = Server::new(snap.history.into_iter().collect());
    srv.bios = snap.bios.into_iter().collect();
    srv.set_ids_state(snap.ids.0, snap.ids.1, snap.ids.2);
    srv.chatter = Chatter { on: false, rate: snap.chatter_rate, mention_pct: snap.chatter_mention_pct, here_only: snap.chatter_here_only };
    srv.auto_reply = snap.auto_reply;
    srv.latency_ms = snap.latency_ms;
    super::server::refresh_member_lists(&mut s);
    Ok((s, srv))
}

/// Write atomically (temp file + rename), owner-only.
pub fn save(dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{FILE}.tmp"));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, dir.join(FILE))
}

pub fn load(dir: &Path) -> Option<Result<(Store, Server), String>> {
    let bytes = std::fs::read(dir.join(FILE)).ok()?;
    Some(from_json(&bytes))
}
