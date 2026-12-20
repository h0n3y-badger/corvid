//! Dispatch tests on synthetic fixtures (no real user data).
// SPDX-License-Identifier: MIT

use crate::dispatch::{Dispatcher, apply_around, apply_history, apply_newer};
use crate::event::Event;
use crate::model::*;
use crate::store::{ChannelMessages, MAX_MESSAGES_PER_CHANNEL, MemberListItem, Store};
use base64::Engine;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;

const ME: Id = Id(1);
const ALICE: Id = Id(2);
const G: Id = Id(100);
const GENERAL: Id = Id(111);
const VOICE: Id = Id(112);
const DM: Id = Id(900);

fn ready_fixture() -> Value {
    let proto = base64::engine::general_purpose::STANDARD.encode(crate::proto::encode_status(Status::Dnd));
    json!({
        "v": 9,
        "user": {"id": "1", "username": "me", "global_name": "Me", "discriminator": "0", "avatar": null, "premium_type": 2},
        "users": [
            {"id": "2", "username": "alice", "global_name": "Alice", "discriminator": "0", "avatar": "abc"},
            {"id": "3", "username": "bob", "discriminator": "0"}
        ],
        "session_id": "sess123",
        "resume_gateway_url": "wss://gateway-test.discord.gg",
        "guilds": [
            {
                "id": "100",
                "properties": {"name": "Test Guild", "icon": null, "owner_id": "2", "default_message_notifications": 1},
                "roles": [
                    {"id": "100", "name": "@everyone", "permissions": "1049600", "position": 0, "color": 0},
                    {"id": "300", "name": "Mods", "permissions": "8192", "position": 1, "color": 16711680, "hoist": true}
                ],
                "emojis": [{"id": "500", "name": "pog", "animated": false}],
                "stickers": [],
                "channels": [
                    {"id": "110", "type": 4, "name": "Text", "position": 0},
                    {"id": "111", "type": 0, "name": "general", "parent_id": "110", "position": 0, "last_message_id": "1000"},
                    {"id": "112", "type": 2, "name": "Voice", "parent_id": "110", "position": 0}
                ],
                "threads": [{"id": "113", "type": 11, "name": "a thread", "parent_id": "111", "thread_metadata": {"archived": false}}],
                "member_count": 3,
                "data_mode": "full"
            },
            {"id": "200", "unavailable": true}
        ],
        "merged_members": [[{"user_id": "1", "roles": ["300"], "nick": "MeNick", "joined_at": "2020-01-01T00:00:00+00:00"}], []],
        "private_channels": [{"id": "900", "type": 1, "recipient_ids": ["2"], "last_message_id": "950"}],
        "relationships": [{"id": "2", "type": 1, "nickname": null, "user_id": "2"}],
        "read_state": {"entries": [
            {"id": "111", "last_message_id": "999", "mention_count": 2},
            {"id": "777", "read_state_type": 1, "badge_count": 3}
        ], "partial": false, "version": 1},
        "user_guild_settings": {"entries": [
            {"guild_id": "100", "muted": false, "message_notifications": 3, "suppress_everyone": true, "suppress_roles": false,
             "channel_overrides": [
                {"channel_id": "112", "muted": true, "mute_config": null, "collapsed": false, "message_notifications": 3},
                {"channel_id": "110", "muted": false, "collapsed": true, "message_notifications": 3}
             ]},
            {"guild_id": null, "muted": false, "message_notifications": 3, "channel_overrides": []}
        ], "partial": false},
        "user_settings_proto": proto,
        "sessions": [{"session_id": "sess123", "status": "online"}]
    })
}

fn setup(log: bool) -> (Store, Dispatcher, Vec<Event>) {
    let mut s = Store::default();
    let mut d = Dispatcher::new(log, Arc::new(Mutex::new(None)));
    let ev = d.apply(&mut s, "READY", &ready_fixture());
    (s, d, ev)
}

fn msg(id: u64, channel: Id, author: Id, content: &str) -> Value {
    json!({
        "id": id.to_string(), "channel_id": channel.to_string(), "guild_id": if channel == DM { Value::Null } else { json!("100") },
        "author": {"id": author.to_string(), "username": if author == ME { "me" } else { "alice" }, "discriminator": "0"},
        "content": content, "timestamp": "2026-12-18T10:00:00.000000+00:00", "edited_timestamp": null,
        "mentions": [], "mention_roles": [], "mention_everyone": false, "attachments": [], "embeds": [], "type": 0, "flags": 0
    })
}

#[test]
fn ready_populates_store() {
    let (s, _, ev) = setup(false);
    assert!(ev.contains(&Event::Ready));
    assert!(s.ready);
    assert_eq!(s.me.id, ME);
    assert!(s.has_nitro());
    assert_eq!(s.guilds[&G].name, "Test Guild");
    assert_eq!(s.guilds[&G].owner_id, ALICE);
    assert_eq!(s.guilds[&G].default_message_notifications, 1);
    assert!(s.guilds[&Id(200)].unavailable);
    assert_eq!(s.channels[&GENERAL].guild_id, Some(G));
    assert_eq!(s.channels[&Id(113)].kind, ChannelKind::PublicThread);
    assert_eq!(s.display_name(Some(G), ME), "MeNick");
    assert_eq!(s.display_name(None, ALICE), "Alice");
    assert_eq!(s.member_color(G, ME), Some(16_711_680));
    assert!(s.permissions(ME, GENERAL) & perms::MANAGE_MESSAGES != 0);
    assert_eq!(s.read_states[&GENERAL].mention_count, 2);
    assert!(!s.read_states.contains_key(&Id(777)));
    assert!(s.is_unread(GENERAL));
    assert!(s.is_channel_muted(VOICE));
    assert!(s.guild_settings[&G].collapsed_channels.contains(&Id(110)));
    assert!(s.guild_settings[&G].suppress_everyone);
    assert_eq!(s.status, Status::Dnd);
    assert_eq!(s.private_channels, vec![DM]);
    assert_eq!(s.channels[&DM].recipient_ids, vec![ALICE]);
    assert_eq!(s.channel_name(DM), "Alice");
    assert_eq!(s.relationships[&ALICE].kind, RelationshipKind::Friend);
    assert_eq!(s.session_id.as_deref(), Some("sess123"));
    assert_eq!(s.active_threads(GENERAL), vec![Id(113)]);
    let tree = s.channel_tree(G);
    assert_eq!(tree.categories, vec![(Id(110), vec![GENERAL, VOICE])]);
}

#[test]
fn mentions_and_notifications() {
    let (mut s, mut d, _) = setup(false);
    s.messages.insert(GENERAL, ChannelMessages::default());
    // direct mention from alice
    let mut m = msg(1001, GENERAL, ALICE, "hi <@1>");
    m["mentions"] = json!([{"id": "1", "username": "me"}]);
    let ev = d.apply(&mut s, "MESSAGE_CREATE", &m);
    assert_eq!(s.read_states[&GENERAL].mention_count, 3);
    assert!(ev.contains(&Event::Mentioned { channel: GENERAL, message: Id(1001) }));
    assert!(ev.contains(&Event::MessageNotify { channel: GENERAL, message: Id(1001) }), "guild default: mentions only");
    assert!(ev.contains(&Event::MessagesChanged { channel: GENERAL }));
    assert_eq!(s.channels[&GENERAL].last_message_id, Some(Id(1001)));

    // @everyone is suppressed by settings
    let mut m = msg(1002, GENERAL, ALICE, "@everyone");
    m["mention_everyone"] = json!(true);
    let ev = d.apply(&mut s, "MESSAGE_CREATE", &m);
    assert_eq!(s.read_states[&GENERAL].mention_count, 3);
    assert!(!ev.iter().any(|e| matches!(e, Event::Mentioned { .. } | Event::MessageNotify { .. })));

    // role mention of a role we have
    let mut m = msg(1003, GENERAL, ALICE, "<@&300>");
    m["mention_roles"] = json!(["300"]);
    d.apply(&mut s, "MESSAGE_CREATE", &m);
    assert_eq!(s.read_states[&GENERAL].mention_count, 4);

    // focused channel: event but no badge increment
    *d.focused.lock() = Some(GENERAL);
    let mut m = msg(1004, GENERAL, ALICE, "<@1>");
    m["mentions"] = json!([{"id": "1", "username": "me"}]);
    let ev = d.apply(&mut s, "MESSAGE_CREATE", &m);
    assert_eq!(s.read_states[&GENERAL].mention_count, 4);
    assert!(ev.iter().any(|e| matches!(e, Event::Mentioned { .. })));
    *d.focused.lock() = None;

    // DMs always count and notify
    let ev = d.apply(&mut s, "MESSAGE_CREATE", &msg(1005, DM, ALICE, "yo"));
    assert_eq!(s.read_states[&DM].mention_count, 1);
    assert!(ev.contains(&Event::MessageNotify { channel: DM, message: Id(1005) }));

    // our own message marks the channel read
    d.apply(&mut s, "MESSAGE_CREATE", &msg(1006, GENERAL, ME, "mine"));
    assert_eq!(s.read_states[&GENERAL].mention_count, 0);
    assert_eq!(s.read_states[&GENERAL].last_message_id, Some(Id(1006)));
    assert!(!s.is_unread(GENERAL));
    assert_eq!(s.messages[&GENERAL].messages.len(), 5);
}

#[test]
fn muted_channel_no_notify_but_direct_mention_counts() {
    let (mut s, mut d, _) = setup(false);
    let plain = d.apply(&mut s, "MESSAGE_CREATE", &msg(1001, VOICE, ALICE, "text in voice chat"));
    assert!(!plain.iter().any(|e| matches!(e, Event::MessageNotify { .. })));
    let mut m = msg(1002, VOICE, ALICE, "<@1>");
    m["mentions"] = json!([{"id": "1", "username": "me"}]);
    let ev = d.apply(&mut s, "MESSAGE_CREATE", &m);
    assert_eq!(s.read_states[&VOICE].mention_count, 1);
    assert!(ev.iter().any(|e| matches!(e, Event::Mentioned { .. })));
    assert!(!ev.iter().any(|e| matches!(e, Event::MessageNotify { .. })));
}

#[test]
fn nonce_replaces_pending_echo() {
    let (mut s, mut d, _) = setup(false);
    let echo = Message {
        id: Id(5000),
        channel_id: GENERAL,
        content: "hello".into(),
        nonce: Some(json!("5000")),
        local: LocalMeta { pending: true, ..Default::default() },
        ..Default::default()
    };
    let mut w = ChannelMessages::default();
    w.messages.push_back(echo);
    s.messages.insert(GENERAL, w);
    let mut m = msg(1001, GENERAL, ME, "hello");
    m["nonce"] = json!("5000");
    d.apply(&mut s, "MESSAGE_CREATE", &m);
    let w = &s.messages[&GENERAL];
    assert_eq!(w.messages.len(), 1);
    assert_eq!(w.messages[0].id, Id(1001));
    assert!(!w.messages[0].local.pending);
    // a duplicate MESSAGE_CREATE (e.g. REST already inserted it) doesn't duplicate
    d.apply(&mut s, "MESSAGE_CREATE", &m);
    assert_eq!(s.messages[&GENERAL].messages.len(), 1);
}

#[test]
fn live_messages_stay_before_pending_echoes() {
    let (mut s, mut d, _) = setup(false);
    let mut w = ChannelMessages::default();
    w.messages.push_back(Message { id: Id(10), channel_id: GENERAL, ..Default::default() });
    w.messages.push_back(Message { id: Id(99_999), channel_id: GENERAL, local: LocalMeta { pending: true, ..Default::default() }, ..Default::default() });
    s.messages.insert(GENERAL, w);
    d.apply(&mut s, "MESSAGE_CREATE", &msg(20, GENERAL, ALICE, "x"));
    let ids: Vec<Id> = s.messages[&GENERAL].messages.iter().map(|m| m.id).collect();
    assert_eq!(ids, vec![Id(10), Id(20), Id(99_999)]);
}

#[test]
fn message_logger_keeps_deletes_and_edits() {
    let (mut s, mut d, _) = setup(true);
    s.messages.insert(GENERAL, ChannelMessages::default());
    d.apply(&mut s, "MESSAGE_CREATE", &msg(1001, GENERAL, ALICE, "first"));
    let ev = d.apply(&mut s, "MESSAGE_UPDATE", &json!({"id": "1001", "channel_id": "111", "content": "second", "edited_timestamp": "2026-12-18T10:05:00+00:00"}));
    assert!(ev.contains(&Event::MessagesChanged { channel: GENERAL }));
    let m = &s.messages[&GENERAL].messages[0];
    assert_eq!(m.content, "second");
    assert_eq!(m.local.edits.len(), 1);
    assert_eq!(m.local.edits[0].0, "first");
    assert_eq!(m.local.edits[0].1, Id(1001).timestamp_ms() as i64);
    // embed-only update doesn't log an edit
    d.apply(&mut s, "MESSAGE_UPDATE", &json!({"id": "1001", "channel_id": "111", "embeds": [{"type": "link", "url": "https://x.y"}]}));
    let m = &s.messages[&GENERAL].messages[0];
    assert_eq!(m.local.edits.len(), 1);
    assert_eq!(m.embeds.len(), 1);
    assert_eq!(m.author.id, ALICE, "partial update keeps other fields");

    d.apply(&mut s, "MESSAGE_DELETE", &json!({"id": "1001", "channel_id": "111", "guild_id": "100"}));
    let m = &s.messages[&GENERAL].messages[0];
    assert!(m.local.deleted_at.is_some());
    assert!(s.logged_deletes.contains(&Id(1001)));
    // unknown message: ignored, no event
    let ev = d.apply(&mut s, "MESSAGE_DELETE", &json!({"id": "4242", "channel_id": "111"}));
    assert!(ev.is_empty());
    // bulk
    d.apply(&mut s, "MESSAGE_CREATE", &msg(1002, GENERAL, ALICE, "b"));
    d.apply(&mut s, "MESSAGE_DELETE_BULK", &json!({"ids": ["1002"], "channel_id": "111"}));
    assert!(s.logged_deletes.contains(&Id(1002)));
}

#[test]
fn without_logger_deletes_remove() {
    let (mut s, mut d, _) = setup(false);
    s.messages.insert(GENERAL, ChannelMessages::default());
    d.apply(&mut s, "MESSAGE_CREATE", &msg(1001, GENERAL, ALICE, "first"));
    d.apply(&mut s, "MESSAGE_UPDATE", &json!({"id": "1001", "channel_id": "111", "content": "second"}));
    assert!(s.messages[&GENERAL].messages[0].local.edits.is_empty());
    d.apply(&mut s, "MESSAGE_DELETE", &json!({"id": "1001", "channel_id": "111"}));
    assert!(s.messages[&GENERAL].messages.is_empty());
    assert!(s.logged_deletes.is_empty());
}

#[test]
fn reactions() {
    let (mut s, mut d, _) = setup(false);
    s.messages.insert(GENERAL, ChannelMessages::default());
    d.apply(&mut s, "MESSAGE_CREATE", &msg(1001, GENERAL, ALICE, "react to me"));
    let add = |user: &str, e: Value| json!({"user_id": user, "channel_id": "111", "message_id": "1001", "guild_id": "100", "emoji": e, "burst": false, "type": 0});
    d.apply(&mut s, "MESSAGE_REACTION_ADD", &add("2", json!({"id": null, "name": "👍"})));
    d.apply(&mut s, "MESSAGE_REACTION_ADD", &add("1", json!({"id": null, "name": "👍"})));
    d.apply(&mut s, "MESSAGE_REACTION_ADD", &add("1", json!({"id": "500", "name": "pog"})));
    let r = &s.messages[&GENERAL].messages[0].reactions;
    assert_eq!(r.len(), 2);
    assert_eq!((r[0].count, r[0].me), (2, true));
    // Our own add delivered twice (resume replay) counts once.
    d.apply(&mut s, "MESSAGE_REACTION_ADD", &add("1", json!({"id": null, "name": "👍"})));
    assert_eq!(s.messages[&GENERAL].messages[0].reactions[0].count, 2);
    d.apply(&mut s, "MESSAGE_REACTION_REMOVE", &add("1", json!({"id": null, "name": "👍"})));
    let r = &s.messages[&GENERAL].messages[0].reactions;
    assert_eq!((r[0].count, r[0].me), (1, false));
    // ...and so does our own remove.
    d.apply(&mut s, "MESSAGE_REACTION_REMOVE", &add("1", json!({"id": null, "name": "👍"})));
    assert_eq!(s.messages[&GENERAL].messages[0].reactions[0].count, 1);
    d.apply(&mut s, "MESSAGE_REACTION_REMOVE_EMOJI", &json!({"channel_id": "111", "message_id": "1001", "emoji": {"id": "500", "name": "pog"}}));
    assert_eq!(s.messages[&GENERAL].messages[0].reactions.len(), 1);
    d.apply(&mut s, "MESSAGE_REACTION_REMOVE_ALL", &json!({"channel_id": "111", "message_id": "1001"}));
    assert!(s.messages[&GENERAL].messages[0].reactions.is_empty());
}

#[test]
fn member_list_ops() {
    let (mut s, mut d, _) = setup(false);
    let member = |id: &str, name: &str| json!({"member": {"user": {"id": id, "username": name}, "roles": [], "presence": {"user": {"id": id}, "status": "online", "activities": []}}});
    let ev = d.apply(&mut s, "GUILD_MEMBER_LIST_UPDATE", &json!({
        "guild_id": "100", "id": "everyone", "member_count": 3, "online_count": 2,
        "groups": [{"id": "300", "count": 1}, {"id": "online", "count": 1}],
        "ops": [{"op": "SYNC", "range": [0, 99], "items": [
            {"group": {"id": "300", "count": 1}}, member("1", "me"),
            {"group": {"id": "online", "count": 1}}, member("2", "alice")
        ]}]
    }));
    assert!(ev.contains(&Event::MemberListChanged { guild: G }));
    let l = &s.member_lists[&G];
    assert_eq!(l.items.len(), 4);
    assert_eq!(l.items[1], MemberListItem::Member(ME));
    assert_eq!((l.online_count, l.member_count), (2, 3));
    assert_eq!(s.presences[&ALICE].status, Status::Online);
    assert!(s.members[&G].contains_key(&ALICE));

    d.apply(&mut s, "GUILD_MEMBER_LIST_UPDATE", &json!({
        "guild_id": "100", "id": "everyone", "groups": [{"id": "300", "count": 1}, {"id": "online", "count": 2}],
        "ops": [{"op": "INSERT", "index": 4, "item": member("3", "bob")}]
    }));
    let l = &s.member_lists[&G];
    assert_eq!(l.items.len(), 5);
    assert_eq!(l.items[2], MemberListItem::Group { id: "online".into(), count: 2 });
    d.apply(&mut s, "GUILD_MEMBER_LIST_UPDATE", &json!({"guild_id": "100", "id": "everyone", "ops": [{"op": "DELETE", "index": 3}]}));
    assert_eq!(s.member_lists[&G].items[3], MemberListItem::Member(Id(3)));
    d.apply(&mut s, "GUILD_MEMBER_LIST_UPDATE", &json!({"guild_id": "100", "id": "everyone", "ops": [{"op": "UPDATE", "index": 3, "item": member("2", "alice")}]}));
    assert_eq!(s.member_lists[&G].items[3], MemberListItem::Member(ALICE));
    d.apply(&mut s, "GUILD_MEMBER_LIST_UPDATE", &json!({"guild_id": "100", "id": "everyone", "ops": [{"op": "INVALIDATE", "range": [0, 99]}]}));
    assert!(s.member_lists[&G].items.is_empty());
    // a different list id resets
    d.apply(&mut s, "GUILD_MEMBER_LIST_UPDATE", &json!({"guild_id": "100", "id": "123456", "ops": [{"op": "SYNC", "range": [0, 99], "items": [member("2", "alice")]}]}));
    assert_eq!(s.member_lists[&G].items, vec![MemberListItem::Member(ALICE)]);
    assert_eq!(s.member_lists[&G].list_id, "123456");
}

#[test]
fn voice_server_combines_with_our_session_in_either_order() {
    for server_first in [false, true] {
        let (mut s, mut d, _) = setup(false);
        let vs = json!({"guild_id": "100", "channel_id": "112", "user_id": "1", "session_id": "vsess", "self_mute": false, "self_deaf": false, "member": {"user": {"id": "1", "username": "me"}, "roles": ["300"]}});
        let srv = json!({"token": "vtoken", "guild_id": "100", "endpoint": "c-test01.discord.media:443"});
        let mut ev = Vec::new();
        if server_first {
            ev.extend(d.apply(&mut s, "VOICE_SERVER_UPDATE", &srv));
            ev.extend(d.apply(&mut s, "VOICE_STATE_UPDATE", &vs));
        } else {
            ev.extend(d.apply(&mut s, "VOICE_STATE_UPDATE", &vs));
            ev.extend(d.apply(&mut s, "VOICE_SERVER_UPDATE", &srv));
        }
        let info = ev.iter().find_map(|e| if let Event::VoiceServer(i) = e { Some(i.clone()) } else { None }).expect("VoiceServer");
        assert_eq!(info.endpoint, "c-test01.discord.media:443");
        assert_eq!(info.token, "vtoken");
        assert_eq!(info.session_id, "vsess");
        assert_eq!((info.server_id, info.channel_id, info.user_id), (G, VOICE, ME));
        assert_eq!(s.voice_members(VOICE).len(), 1);
        assert!(s.my_voice_state().is_some());
        // leave
        let ev = d.apply(&mut s, "VOICE_STATE_UPDATE", &json!({"guild_id": "100", "channel_id": null, "user_id": "1", "session_id": "vsess"}));
        assert!(ev.contains(&Event::VoiceStatesChanged { server: G }));
        assert!(s.my_voice_state().is_none());
    }
}

#[test]
fn dm_call_voice_states_keyed_by_channel() {
    let (mut s, mut d, _) = setup(false);
    d.apply(&mut s, "VOICE_STATE_UPDATE", &json!({"channel_id": "900", "user_id": "2", "session_id": "x"}));
    assert_eq!(s.voice_members(DM).len(), 1);
    d.apply(&mut s, "VOICE_STATE_UPDATE", &json!({"channel_id": null, "user_id": "2", "session_id": "x"}));
    assert!(s.voice_members(DM).is_empty());
}

#[test]
fn dm_call_lifecycle() {
    let (mut s, mut d, _) = setup(false);
    // Alice calls: CALL_CREATE with her voice state, ringing us.
    let ev = d.apply(&mut s, "CALL_CREATE", &json!({
        "channel_id": "900", "message_id": "4194304000", "region": "rotterdam", "ringing": ["1"],
        "voice_states": [{"user_id": "2", "session_id": "x", "self_mute": false}]
    }));
    assert!(ev.contains(&Event::CallChanged { channel: DM }));
    assert!(ev.contains(&Event::VoiceStatesChanged { server: DM }));
    assert_eq!(s.voice_members(DM).len(), 1, "voice state without channel_id lands in the DM");
    let c = s.call(DM).expect("call");
    assert!(c.is_ringing(ME));
    assert_eq!(c.region.as_deref(), Some("rotterdam"));
    assert_eq!(c.started_ms(), Some(Id(4194304000).timestamp_ms()));
    assert_eq!(s.incoming_calls(), vec![DM]);
    // We join: our voice state, then CALL_UPDATE without us in ringing.
    d.apply(&mut s, "VOICE_STATE_UPDATE", &json!({"channel_id": "900", "user_id": "1", "session_id": "me"}));
    assert!(s.incoming_calls().is_empty(), "not incoming once we're in it");
    d.apply(&mut s, "CALL_UPDATE", &json!({"channel_id": "900", "message_id": "4194304000", "region": "rotterdam", "ringing": []}));
    assert!(s.calls[&DM].ringing.is_empty());
    assert_eq!(s.voice_members(DM).len(), 2);
    // CALL_DELETE unavailable keeps the call; a real delete drops it and
    // everyone but us (our own VOICE_STATE_UPDATE follows separately).
    d.apply(&mut s, "CALL_DELETE", &json!({"channel_id": "900", "unavailable": true}));
    assert!(s.calls[&DM].unavailable);
    let ev = d.apply(&mut s, "CALL_DELETE", &json!({"channel_id": "900"}));
    assert!(ev.contains(&Event::CallChanged { channel: DM }));
    assert!(!s.calls.contains_key(&DM));
    assert_eq!(s.voice_members(DM).iter().map(|v| v.user_id).collect::<Vec<_>>(), vec![ME]);
    // A CALL_UPDATE without `ringing` keeps the list.
    d.apply(&mut s, "CALL_CREATE", &json!({"channel_id": "900", "ringing": ["2"], "voice_states": []}));
    d.apply(&mut s, "CALL_UPDATE", &json!({"channel_id": "900", "region": "us-east"}));
    assert_eq!(s.calls[&DM].ringing, vec![ALICE]);
    assert!(s.incoming_calls().is_empty(), "ringing someone else is not incoming");
}

#[test]
fn guild_lifecycle_and_threads() {
    let (mut s, mut d, _) = setup(false);
    let ev = d.apply(&mut s, "GUILD_CREATE", &json!({"id": "200", "properties": {"name": "Late", "owner_id": "1"}, "roles": [], "channels": [{"id": "210", "type": 0, "name": "x"}]}));
    assert!(ev.contains(&Event::GuildChanged(Id(200))));
    assert!(!s.guilds[&Id(200)].unavailable);
    assert_eq!(s.guilds[&Id(200)].name, "Late");
    assert_eq!(s.channels[&Id(210)].guild_id, Some(Id(200)));
    d.apply(&mut s, "GUILD_UPDATE", &json!({"id": "200", "name": "Renamed", "owner_id": "1"}));
    assert_eq!(s.guilds[&Id(200)].name, "Renamed");
    d.apply(&mut s, "GUILD_ROLE_CREATE", &json!({"guild_id": "200", "role": {"id": "201", "name": "r", "permissions": "0"}}));
    assert_eq!(s.guilds[&Id(200)].roles.len(), 1, "GUILD_UPDATE without roles kept none, role create added one");
    let ev = d.apply(&mut s, "GUILD_DELETE", &json!({"id": "200"}));
    assert!(ev.contains(&Event::GuildRemoved(Id(200))));
    assert!(!s.channels.contains_key(&Id(210)));

    // THREAD_LIST_SYNC replaces active threads under the synced parents
    d.apply(&mut s, "THREAD_LIST_SYNC", &json!({"guild_id": "100", "channel_ids": ["111"], "threads": [
        {"id": "114", "type": 11, "name": "new", "parent_id": "111", "guild_id": "100", "thread_metadata": {"archived": false}}
    ], "members": []}));
    assert!(!s.channels.contains_key(&Id(113)));
    assert_eq!(s.active_threads(GENERAL), vec![Id(114)]);
    d.apply(&mut s, "THREAD_UPDATE", &json!({"id": "114", "type": 11, "name": "new", "parent_id": "111", "guild_id": "100", "thread_metadata": {"archived": true}}));
    assert!(s.active_threads(GENERAL).is_empty());
    d.apply(&mut s, "CHANNEL_DELETE", &json!({"id": "114", "type": 11}));
    assert!(!s.guild_channels[&G].contains(&Id(114)));
}

#[test]
fn window_cap() {
    let (mut s, mut d, _) = setup(false);
    s.messages.insert(GENERAL, ChannelMessages::default());
    for i in 0..(MAX_MESSAGES_PER_CHANNEL as u64 + 5) {
        d.apply(&mut s, "MESSAGE_CREATE", &msg(10_000 + i, GENERAL, ALICE, "spam"));
    }
    let w = &s.messages[&GENERAL];
    assert_eq!(w.messages.len(), MAX_MESSAGES_PER_CHANNEL);
    assert!(w.has_more_before);
    assert_eq!(w.messages[0].id, Id(10_005));
}

fn plain(id: u64) -> Message {
    Message { id: Id(id), channel_id: GENERAL, content: format!("m{id}"), ..Default::default() }
}

#[test]
fn history_pages() {
    let mut s = Store::default();
    // newest first, as Discord returns it
    apply_history(&mut s, GENERAL, vec![plain(30), plain(20), plain(10)], None, 3);
    let w = &s.messages[&GENERAL];
    assert_eq!(w.messages.iter().map(|m| m.id.0).collect::<Vec<_>>(), vec![10, 20, 30]);
    assert!(w.has_more_before);
    apply_history(&mut s, GENERAL, vec![plain(9), plain(5)], Some(Id(10)), 3);
    let w = &s.messages[&GENERAL];
    assert_eq!(w.messages.iter().map(|m| m.id.0).collect::<Vec<_>>(), vec![5, 9, 10, 20, 30]);
    assert!(!w.has_more_before);

    // reload keeps logger state and pending echoes
    let w = s.messages.get_mut(&GENERAL).unwrap();
    w.messages[3].local.deleted_at = Some(1);
    w.messages[4].local.edits.push(("old".into(), 0));
    w.messages.push_back(Message { id: Id(99), local: LocalMeta { pending: true, ..Default::default() }, ..Default::default() });
    apply_history(&mut s, GENERAL, vec![plain(40), plain(30), plain(10)], None, 3);
    let w = &s.messages[&GENERAL];
    assert_eq!(w.messages.iter().map(|m| m.id.0).collect::<Vec<_>>(), vec![10, 20, 30, 40, 99]);
    assert!(w.messages[1].local.deleted_at.is_some());
    assert_eq!(w.messages[2].local.edits.len(), 1);
    assert!(w.messages[4].local.pending);

    // jump
    s.channels.insert(GENERAL, Channel { id: GENERAL, last_message_id: Some(Id(500)), ..Default::default() });
    apply_around(&mut s, GENERAL, vec![plain(210), plain(200), plain(190)], Id(200), 50);
    let w = &s.messages[&GENERAL];
    assert!(w.has_more_after);
    assert_eq!(w.messages.len(), 3);
}

#[test]
fn supplemental_presences_and_voice() {
    let (mut s, mut d, _) = setup(false);
    d.apply(&mut s, "READY_SUPPLEMENTAL", &json!({
        "merged_presences": {
            "friends": [{"user_id": "2", "status": "idle", "activities": [{"type": 4, "name": "Custom Status", "state": "busy"}]}],
            "guilds": [[{"user_id": "3", "status": "dnd", "activities": []}], []]
        },
        "merged_members": [[{"user_id": "3", "roles": [], "nick": "Bobby"}], []],
        "guilds": [{"id": "100", "voice_states": [{"user_id": "2", "channel_id": "112", "session_id": "z"}], "embedded_activities": []}],
        "lazy_private_channels": []
    }));
    assert_eq!(s.presences[&ALICE].status, Status::Idle);
    assert_eq!(s.presences[&ALICE].custom_status(), Some("busy"));
    assert_eq!(s.presences[&Id(3)].status, Status::Dnd);
    assert_eq!(s.display_name(Some(G), Id(3)), "Bobby");
    assert_eq!(s.voice_members(VOICE).len(), 1);
}

#[test]
fn read_state_events() {
    let (mut s, mut d, _) = setup(false);
    d.apply(&mut s, "CHANNEL_UNREAD_UPDATE", &json!({"guild_id": "100", "channel_unread_updates": [{"id": "111", "last_message_id": "2000"}]}));
    assert_eq!(s.channels[&GENERAL].last_message_id, Some(Id(2000)));
    d.apply(&mut s, "MESSAGE_ACK", &json!({"channel_id": "111", "message_id": "2000", "version": 5}));
    assert_eq!(s.read_states[&GENERAL].mention_count, 0);
    assert!(!s.is_unread(GENERAL));
}

#[test]
fn settings_updates() {
    let (mut s, mut d, _) = setup(false);
    let proto = base64::engine::general_purpose::STANDARD.encode(crate::proto::encode_status(Status::Idle));
    let ev = d.apply(&mut s, "USER_SETTINGS_PROTO_UPDATE", &json!({"settings": {"type": 1, "proto": proto}, "partial": true}));
    assert!(ev.contains(&Event::SettingsChanged));
    assert_eq!(s.status, Status::Idle);
    d.apply(&mut s, "USER_GUILD_SETTINGS_UPDATE", &json!({"guild_id": "100", "muted": true, "mute_config": {"end_time": "2001-01-01T00:00:00+00:00"}, "message_notifications": 0, "channel_overrides": []}));
    assert!(!s.guild_settings[&G].muted, "expired mute");
    d.apply(&mut s, "USER_GUILD_SETTINGS_UPDATE", &json!({"guild_id": "100", "muted": true, "mute_config": null, "message_notifications": 0, "channel_overrides": []}));
    assert!(s.guild_settings[&G].muted);
    assert!(!s.guild_unread(G));
}

#[test]
fn typing_and_presence_and_relationships() {
    let (mut s, mut d, _) = setup(false);
    let ev = d.apply(&mut s, "TYPING_START", &json!({"channel_id": "111", "guild_id": "100", "user_id": "2", "timestamp": 1}));
    assert!(ev.contains(&Event::TypingChanged { channel: GENERAL }));
    assert_eq!(s.typing_users(GENERAL, crate::util::now_ms()), vec![ALICE]);
    let ev = d.apply(&mut s, "MESSAGE_CREATE", &msg(3000, GENERAL, ALICE, "done typing"));
    assert!(ev.contains(&Event::TypingChanged { channel: GENERAL }));
    assert!(s.typing_users(GENERAL, crate::util::now_ms()).is_empty());

    d.apply(&mut s, "PRESENCE_UPDATE", &json!({"user": {"id": "2"}, "status": "dnd", "activities": []}));
    assert_eq!(s.presences[&ALICE].status, Status::Dnd);
    assert_eq!(s.users[&ALICE].username, "alice", "partial presence user doesn't clobber");

    d.apply(&mut s, "RELATIONSHIP_UPDATE", &json!({"id": "2", "nickname": "Al"}));
    assert_eq!(s.relationships[&ALICE].kind, RelationshipKind::Friend);
    assert_eq!(s.display_name(None, ALICE), "Al");
    d.apply(&mut s, "RELATIONSHIP_ADD", &json!({"id": "4", "type": 3, "user": {"id": "4", "username": "carol"}}));
    assert_eq!(s.relationships[&Id(4)].kind, RelationshipKind::Incoming);
    d.apply(&mut s, "RELATIONSHIP_REMOVE", &json!({"id": "4", "type": 3}));
    assert!(!s.relationships.contains_key(&Id(4)));

    d.apply(&mut s, "USER_UPDATE", &json!({"id": "1", "username": "me2", "discriminator": "0"}));
    assert_eq!(s.me.username, "me2");
    assert_eq!(s.me.premium_type, Some(2));
}

#[test]
fn ready_twice_keeps_windows_and_flags_gaps() {
    let (mut s, mut d, _) = setup(true);
    s.messages.insert(GENERAL, ChannelMessages::default());
    d.apply(&mut s, "MESSAGE_CREATE", &msg(900, GENERAL, ALICE, "old"));
    d.apply(&mut s, "MESSAGE_DELETE", &json!({"id": "900", "channel_id": "111"}));
    // reconnect with a fresh READY: general's last_message_id (1000) > window newest (900)
    d.apply(&mut s, "READY", &ready_fixture());
    let w = &s.messages[&GENERAL];
    assert_eq!(w.messages.len(), 1);
    assert!(w.has_more_after);
    assert!(s.logged_deletes.contains(&Id(900)));
}

#[test]
fn newer_pages_walk_a_jumped_window_back_to_the_present() {
    let c = Id(5);
    let m = |id: u64| Message { id: Id(id), channel_id: c, ..Default::default() };
    let mut s = Store::default();
    s.channels.insert(c, Channel { id: c, last_message_id: Some(Id(300)), ..Default::default() });
    // Jumped to message 100: window 90..=110, newer messages exist.
    apply_around(&mut s, c, (90..=110).rev().map(m).collect(), Id(100), 50);
    assert!(s.messages[&c].has_more_after);
    // A full page of newer messages: still not at the present.
    apply_newer(&mut s, c, (111..=160).rev().map(m).collect(), Id(110), 50);
    let w = &s.messages[&c];
    assert!(w.has_more_after);
    assert_eq!(w.messages.back().map(|x| x.id), Some(Id(160)));
    assert!(w.messages.iter().zip(w.messages.iter().skip(1)).all(|(a, b)| a.id < b.id));
    // A short page ending at the channel's last message: present reached.
    apply_newer(&mut s, c, (161..=300).rev().take(20).map(m).collect(), Id(160), 50);
    let w = &s.messages[&c];
    assert!(!w.has_more_after);
    assert_eq!(w.messages.back().map(|x| x.id), Some(Id(300)));
}
