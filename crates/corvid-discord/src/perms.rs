//! Permission computation (Discord's algorithm: @everyone → roles → admin
//! short-circuit → category/channel overwrites: everyone, roles, member;
//! threads inherit from their parent; timeouts strip all but view/history).
// SPDX-License-Identifier: MIT

use crate::model::{Channel, ChannelKind, Id, perms};
use crate::store::{ChannelTree, Store};

/// Guild-wide permissions of `user` (no channel overwrites).
pub fn guild_permissions(store: &Store, user: Id, guild: Id) -> u64 {
    let Some(g) = store.guilds.get(&guild) else { return 0 };
    if g.owner_id == user && user != Id(0) {
        return perms::ALL;
    }
    let member = store.members.get(&guild).and_then(|m| m.get(&user));
    let mut p = g.roles.iter().find(|r| r.id == guild).map(|r| r.permissions).unwrap_or(0);
    if let Some(m) = member {
        for r in &g.roles {
            if m.roles.contains(&r.id) {
                p |= r.permissions;
            }
        }
    }
    if p & perms::ADMINISTRATOR != 0 {
        return perms::ALL;
    }
    if member.is_some_and(is_timed_out) {
        p &= perms::VIEW_CHANNEL | perms::READ_MESSAGE_HISTORY;
    }
    p
}

fn is_timed_out(m: &crate::model::Member) -> bool {
    m.communication_disabled_until
        .as_deref()
        .and_then(crate::util::parse_iso8601_ms)
        .is_some_and(|until| until > crate::util::now_ms() as i64)
}

pub fn channel_permissions(store: &Store, user: Id, channel: Id) -> u64 {
    let Some(mut ch) = store.channels.get(&channel) else { return 0 };
    if ch.kind.is_private() {
        return perms::ALL;
    }
    // Threads use their parent's permissions.
    if ch.kind.is_thread() {
        match ch.parent_id.and_then(|p| store.channels.get(&p)) {
            Some(parent) => ch = parent,
            None => return 0,
        }
    }
    let Some(guild_id) = ch.guild_id else { return 0 };
    let Some(g) = store.guilds.get(&guild_id) else { return 0 };
    if g.owner_id == user && user != Id(0) {
        return perms::ALL;
    }
    let member = store.members.get(&guild_id).and_then(|m| m.get(&user));
    let mut base = g.roles.iter().find(|r| r.id == guild_id).map(|r| r.permissions).unwrap_or(0);
    if let Some(m) = member {
        for r in &g.roles {
            if m.roles.contains(&r.id) {
                base |= r.permissions;
            }
        }
    }
    if base & perms::ADMINISTRATOR != 0 {
        return perms::ALL;
    }
    let p = apply_overwrites(base, ch, guild_id, user, member.map(|m| m.roles.as_slice()).unwrap_or(&[]));
    let mut p = p;
    if member.is_some_and(is_timed_out) {
        p &= perms::VIEW_CHANNEL | perms::READ_MESSAGE_HISTORY;
    }
    // Implicit denies, as Discord applies them.
    if p & perms::VIEW_CHANNEL == 0 {
        return 0;
    }
    if p & perms::SEND_MESSAGES == 0 {
        p &= !(perms::MENTION_EVERYONE | perms::ATTACH_FILES | perms::EMBED_LINKS | (1 << 12));
    }
    if ch.kind.is_voice() && p & perms::CONNECT == 0 {
        p &= !(perms::SPEAK | perms::STREAM | perms::MUTE_MEMBERS | perms::DEAFEN_MEMBERS | perms::MOVE_MEMBERS | perms::USE_VAD);
    }
    p
}

fn apply_overwrites(mut p: u64, ch: &Channel, guild: Id, user: Id, roles: &[Id]) -> u64 {
    if let Some(o) = ch.permission_overwrites.iter().find(|o| o.id == guild) {
        p &= !o.deny;
        p |= o.allow;
    }
    let (mut allow, mut deny) = (0u64, 0u64);
    for o in &ch.permission_overwrites {
        if o.kind == 0 && o.id != guild && roles.contains(&o.id) {
            allow |= o.allow;
            deny |= o.deny;
        }
    }
    p &= !deny;
    p |= allow;
    if let Some(o) = ch.permission_overwrites.iter().find(|o| o.kind == 1 && o.id == user) {
        p &= !o.deny;
        p |= o.allow;
    }
    p
}

/// Voice-like channels sort after text-like ones within a category.
fn voice_like(k: ChannelKind) -> bool {
    k.is_voice()
}

/// Visible, sorted channel tree: Discord sorts by (text-like before
/// voice-like within a category, position, id); categories by (position, id);
/// threads are not part of the tree (the UI lists active ones under parents
/// via `Store::active_threads`). Categories with no visible children are
/// hidden unless we can manage channels.
pub fn channel_tree(store: &Store, guild: Id) -> ChannelTree {
    let mut t = ChannelTree::default();
    let Some(ids) = store.guild_channels.get(&guild) else { return t };
    let me = store.me.id;
    let all: Vec<&Channel> = ids.iter().filter_map(|i| store.channels.get(i)).filter(|c| !c.kind.is_thread()).collect();
    let mut cats: Vec<&Channel> = all.iter().copied().filter(|c| c.kind == ChannelKind::Category).collect();
    cats.sort_by_key(|c| (c.position, c.id));
    let is_cat = |id: Id| cats.iter().any(|c| c.id == id);
    let mut visible: Vec<&Channel> = all
        .iter()
        .copied()
        .filter(|c| c.kind != ChannelKind::Category)
        .filter(|c| channel_permissions(store, me, c.id) & perms::VIEW_CHANNEL != 0)
        .collect();
    visible.sort_by_key(|c| (voice_like(c.kind), c.position, c.id));
    for c in &visible {
        if !c.parent_id.is_some_and(is_cat) {
            t.uncategorized.push(c.id);
        }
    }
    for cat in cats {
        let kids: Vec<Id> = visible.iter().filter(|c| c.parent_id == Some(cat.id)).map(|c| c.id).collect();
        if kids.is_empty() {
            let p = channel_permissions(store, me, cat.id);
            if p & perms::VIEW_CHANNEL == 0 || p & perms::MANAGE_CHANNELS == 0 {
                continue;
            }
        }
        t.categories.push((cat.id, kids));
    }
    t
}

/// Non-archived threads under `parent` that we can see, newest activity first.
pub fn active_threads(store: &Store, parent: Id) -> Vec<Id> {
    let Some(p) = store.channels.get(&parent) else { return Vec::new() };
    let Some(guild) = p.guild_id else { return Vec::new() };
    if channel_permissions(store, store.me.id, parent) & perms::VIEW_CHANNEL == 0 {
        return Vec::new();
    }
    let mut v: Vec<&Channel> = store
        .guild_channels
        .get(&guild)
        .map(|ids| {
            ids.iter()
                .filter_map(|i| store.channels.get(i))
                .filter(|c| c.kind.is_thread() && c.parent_id == Some(parent))
                .filter(|c| !c.thread_metadata.as_ref().is_some_and(|m| m.archived))
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|c| std::cmp::Reverse(c.last_message_id.unwrap_or(c.id)));
    v.into_iter().map(|c| c.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    const G: Id = Id(100);
    const ME: Id = Id(1);
    const OWNER: Id = Id(2);
    const MOD_ROLE: Id = Id(200);
    const MUTED_ROLE: Id = Id(201);
    const ADMIN_ROLE: Id = Id(202);

    fn ch(id: u64, kind: ChannelKind, parent: Option<u64>, pos: i32) -> Channel {
        Channel { id: Id(id), kind, guild_id: Some(G), parent_id: parent.map(Id), position: pos, name: Some(format!("c{id}")), ..Default::default() }
    }

    fn store() -> Store {
        let mut s = Store { me: User { id: ME, username: "me".into(), ..Default::default() }, ..Default::default() };
        let everyone = Role { id: G, permissions: perms::VIEW_CHANNEL | perms::SEND_MESSAGES | perms::READ_MESSAGE_HISTORY | perms::CONNECT, ..Default::default() };
        let modr = Role { id: MOD_ROLE, permissions: perms::MANAGE_MESSAGES | perms::MANAGE_CHANNELS, position: 2, ..Default::default() };
        let muted = Role { id: MUTED_ROLE, position: 1, ..Default::default() };
        let admin = Role { id: ADMIN_ROLE, permissions: perms::ADMINISTRATOR, position: 3, ..Default::default() };
        s.guilds.insert(G, Guild { id: G, owner_id: OWNER, roles: vec![everyone, modr, muted, admin], ..Default::default() });
        let mut members = std::collections::HashMap::new();
        members.insert(ME, Member { user_id: ME, roles: vec![], ..Default::default() });
        s.members.insert(G, members);
        s
    }

    fn add(s: &mut Store, c: Channel) {
        s.guild_channels.entry(G).or_default().push(c.id);
        s.channels.insert(c.id, c);
    }

    fn set_roles(s: &mut Store, roles: Vec<Id>) {
        s.members.get_mut(&G).unwrap().get_mut(&ME).unwrap().roles = roles;
    }

    #[test]
    fn base_and_owner_and_admin() {
        let mut s = store();
        add(&mut s, ch(10, ChannelKind::Text, None, 0));
        let p = s.permissions(ME, Id(10));
        assert!(p & perms::SEND_MESSAGES != 0);
        assert!(p & perms::MANAGE_MESSAGES == 0);
        assert_eq!(s.permissions(OWNER, Id(10)), perms::ALL);
        set_roles(&mut s, vec![ADMIN_ROLE]);
        assert_eq!(s.permissions(ME, Id(10)), perms::ALL);
        assert_eq!(guild_permissions(&s, ME, G), perms::ALL);
    }

    #[test]
    fn overwrite_order_everyone_roles_member() {
        let mut s = store();
        let mut c = ch(10, ChannelKind::Text, None, 0);
        // @everyone can't view; mod role allowed; muted role denies send; member allow send
        c.permission_overwrites = vec![
            Overwrite { id: G, kind: 0, allow: 0, deny: perms::VIEW_CHANNEL },
            Overwrite { id: MOD_ROLE, kind: 0, allow: perms::VIEW_CHANNEL, deny: 0 },
            Overwrite { id: MUTED_ROLE, kind: 0, allow: 0, deny: perms::SEND_MESSAGES },
        ];
        add(&mut s, c);
        assert_eq!(s.permissions(ME, Id(10)), 0, "hidden by @everyone deny");
        set_roles(&mut s, vec![MOD_ROLE]);
        assert!(s.can_view(Id(10)));
        set_roles(&mut s, vec![MOD_ROLE, MUTED_ROLE]);
        let p = s.permissions(ME, Id(10));
        assert!(p & perms::SEND_MESSAGES == 0);
        assert!(p & perms::ATTACH_FILES == 0, "implicit deny without send");
        // role allow beats role deny? No: allows and denies of roles are unioned, allow wins.
        s.channels.get_mut(&Id(10)).unwrap().permission_overwrites.push(Overwrite { id: MOD_ROLE, kind: 0, allow: perms::SEND_MESSAGES, deny: 0 });
        assert!(s.permissions(ME, Id(10)) & perms::SEND_MESSAGES != 0);
        // member overwrite last
        s.channels.get_mut(&Id(10)).unwrap().permission_overwrites.push(Overwrite { id: ME, kind: 1, allow: 0, deny: perms::SEND_MESSAGES });
        assert!(s.permissions(ME, Id(10)) & perms::SEND_MESSAGES == 0);
    }

    #[test]
    fn timeout_strips_all_but_view_and_history() {
        let mut s = store();
        add(&mut s, ch(10, ChannelKind::Text, None, 0));
        let future = crate::util::format_iso8601(crate::util::now_ms() as i64 + 3_600_000);
        s.members.get_mut(&G).unwrap().get_mut(&ME).unwrap().communication_disabled_until = Some(future);
        assert_eq!(s.permissions(ME, Id(10)), perms::VIEW_CHANNEL | perms::READ_MESSAGE_HISTORY);
        let past = crate::util::format_iso8601(crate::util::now_ms() as i64 - 1000);
        s.members.get_mut(&G).unwrap().get_mut(&ME).unwrap().communication_disabled_until = Some(past);
        assert!(s.permissions(ME, Id(10)) & perms::SEND_MESSAGES != 0);
    }

    #[test]
    fn threads_use_parent_and_dms_all() {
        let mut s = store();
        let mut parent = ch(10, ChannelKind::Text, None, 0);
        parent.permission_overwrites = vec![Overwrite { id: G, kind: 0, allow: 0, deny: perms::VIEW_CHANNEL }];
        add(&mut s, parent);
        add(&mut s, ch(11, ChannelKind::PublicThread, Some(10), 0));
        assert_eq!(s.permissions(ME, Id(11)), 0);
        s.channels.insert(Id(50), Channel { id: Id(50), kind: ChannelKind::Dm, ..Default::default() });
        assert_eq!(s.permissions(ME, Id(50)), perms::ALL);
        assert_eq!(s.permissions(ME, Id(999)), 0);
    }

    #[test]
    fn tree_sorting_and_hiding() {
        let mut s = store();
        add(&mut s, ch(1000, ChannelKind::Category, None, 1));
        add(&mut s, ch(1001, ChannelKind::Category, None, 0));
        let mut hidden_cat = ch(1002, ChannelKind::Category, None, 2);
        hidden_cat.permission_overwrites = vec![Overwrite { id: G, kind: 0, allow: 0, deny: perms::VIEW_CHANNEL }];
        add(&mut s, hidden_cat);
        add(&mut s, ch(1003, ChannelKind::Category, None, 3)); // empty, viewable, can't manage
        add(&mut s, ch(20, ChannelKind::Voice, Some(1000), 0));
        add(&mut s, ch(21, ChannelKind::Text, Some(1000), 5));
        add(&mut s, ch(22, ChannelKind::Announcement, Some(1000), 1));
        add(&mut s, ch(23, ChannelKind::Stage, Some(1000), 0));
        add(&mut s, ch(25, ChannelKind::Text, Some(1000), 1)); // same position as 22: id order
        add(&mut s, ch(30, ChannelKind::Text, Some(1001), 0));
        let mut secret = ch(31, ChannelKind::Text, Some(1001), 1);
        secret.permission_overwrites = vec![Overwrite { id: G, kind: 0, allow: 0, deny: perms::VIEW_CHANNEL }];
        add(&mut s, secret);
        let mut in_hidden = ch(40, ChannelKind::Text, Some(1002), 0);
        in_hidden.permission_overwrites = vec![Overwrite { id: G, kind: 0, allow: 0, deny: perms::VIEW_CHANNEL }];
        add(&mut s, in_hidden);
        add(&mut s, ch(5, ChannelKind::Voice, None, 0));
        add(&mut s, ch(6, ChannelKind::Text, None, 9));
        add(&mut s, ch(7, ChannelKind::PublicThread, Some(6), 0));

        let t = s.channel_tree(G);
        assert_eq!(t.uncategorized, vec![Id(6), Id(5)]);
        assert_eq!(t.categories, vec![(Id(1001), vec![Id(30)]), (Id(1000), vec![Id(22), Id(25), Id(21), Id(20), Id(23)])]);

        // With MANAGE_CHANNELS the empty viewable category shows.
        set_roles(&mut s, vec![MOD_ROLE]);
        let t = s.channel_tree(G);
        assert!(t.categories.iter().any(|(c, k)| *c == Id(1003) && k.is_empty()));
        assert!(!t.categories.iter().any(|(c, _)| *c == Id(1002)));
    }

    #[test]
    fn active_threads_filter() {
        let mut s = store();
        add(&mut s, ch(10, ChannelKind::Text, None, 0));
        let mut t1 = ch(11, ChannelKind::PublicThread, Some(10), 0);
        t1.last_message_id = Some(Id(500));
        let mut t2 = ch(12, ChannelKind::PublicThread, Some(10), 0);
        t2.last_message_id = Some(Id(900));
        let mut t3 = ch(13, ChannelKind::PublicThread, Some(10), 0);
        t3.thread_metadata = Some(ThreadMetadata { archived: true, ..Default::default() });
        add(&mut s, t1);
        add(&mut s, t2);
        add(&mut s, t3);
        assert_eq!(s.active_threads(Id(10)), vec![Id(12), Id(11)]);
    }
}
