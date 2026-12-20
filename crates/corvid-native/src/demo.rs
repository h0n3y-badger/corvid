//! A rich synthetic store for `corvid-native --demo`: guilds (one in a
//! folder), categories, every channel kind, threads, DMs and a group DM,
//! roles with colors, presences, a long history that exercises every
//! markdown AST variant, replies, forwards, attachments, embeds, reactions,
//! stickers, pending/failed sends, MessageLogger deletes and edits, typing
//! users and voice members. Nothing here touches the network.
// SPDX-License-Identifier: MIT

use corvid_discord::markdown::{Block, Inline};
use corvid_discord::model::*;
use corvid_discord::store::{ChannelMessages, MemberList, MemberListItem};
use corvid_discord::Store;
use std::collections::{HashMap, HashSet, VecDeque};

pub const ME: Id = Id(100);
pub const G_MAIN: Id = Id(1001);
pub const G_RUST: Id = Id(1002);
pub const G_CAT: Id = Id(1003);
pub const G_LAB: Id = Id(1004);
pub const G_RUN: Id = Id(1005);
pub const CH_GENERAL: Id = Id(10_010);
pub const CH_OFFTOPIC: Id = Id(10_011);
pub const CH_DEV: Id = Id(10_012);
pub const CH_MEDIA: Id = Id(10_013);
pub const CH_RULES: Id = Id(10_001);
pub const CH_ANN: Id = Id(10_002);
pub const CH_FORUM: Id = Id(10_020);
pub const CH_LOUNGE: Id = Id(10_030);
pub const CH_GAMING: Id = Id(10_031);
pub const CH_STAGE: Id = Id(10_032);
pub const TH_RELEASE: Id = Id(10_040);
pub const TH_GPUI: Id = Id(10_041);
pub const DM_ALICE: Id = Id(20_001);
pub const DM_BRAM: Id = Id(20_002);
pub const DM_GROUP: Id = Id(20_003);
pub const DM_BOT: Id = Id(20_004);
const R_ADMIN: Id = Id(5_001);
const R_MOD: Id = Id(5_002);
const R_CONTRIB: Id = Id(5_003);
const R_MEMBER: Id = Id(5_004);
const E_CORVID: Id = Id(7_001);
const E_PARTY: Id = Id(7_002);
const E_THINK: Id = Id(7_003);
const E_FERRIS: Id = Id(7_004);

struct U(&'static str, &'static str, Status, Option<&'static str>);
const USERS: &[U] = &[
    U("alice", "Alice", Status::Online, Some("shipping it 🚀")),
    U("bram", "Bram", Status::Online, None),
    U("cass", "Cass", Status::Idle, Some("afk, back at 5")),
    U("dana", "Dana", Status::Dnd, Some("focus mode")),
    U("eli", "Eli", Status::Online, None),
    U("fern", "Fern", Status::Online, None),
    U("gus", "Gus", Status::Offline, None),
    U("hana", "Hana", Status::Idle, None),
    U("ivo", "Ivo", Status::Online, None),
    U("jun", "Jun", Status::Offline, None),
    U("kai", "Kai", Status::Online, Some("🦀 rewriting it in rust")),
    U("lumi", "Lumi", Status::Offline, None),
    U("mo", "Mo", Status::Dnd, None),
    U("nell", "Nell", Status::Offline, None),
    U("otto", "Otto", Status::Online, None),
    U("pia", "Pia", Status::Offline, None),
    U("quinn", "Quinn", Status::Idle, None),
    U("rex", "Rex", Status::Offline, None),
];

fn uid(i: usize) -> Id {
    Id(101 + i as u64)
}
const ALICE: Id = Id(101);
const BRAM: Id = Id(102);
const CASS: Id = Id(103);
const DANA: Id = Id(104);
const ELI: Id = Id(105);
const FERN: Id = Id(106);
const GUS: Id = Id(107);
const HANA: Id = Id(108);
const IVO: Id = Id(109);
const KAI: Id = Id(111);
const BOT: Id = Id(190);
const SPAM: Id = Id(191);

pub fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339()).unwrap_or_default()
}

fn t(s: &str) -> Inline {
    Inline::Text(s.into())
}
fn p(v: Vec<Inline>) -> Block {
    Block::Paragraph(v)
}

struct B {
    s: Store,
    ast: HashMap<Id, Vec<Block>>,
    seq: u64,
}

impl B {
    fn user(&self, id: Id) -> User {
        self.s.users.get(&id).cloned().unwrap_or_default()
    }
    fn mid(&mut self, ms: i64) -> Id {
        self.seq += 1;
        Id(Id::from_timestamp_ms(ms as u64).0 + self.seq % 4096)
    }
    fn msg(&mut self, ch: Id, author: Id, ms: i64, content: &str) -> Message {
        let id = self.mid(ms);
        let guild = self.s.channels.get(&ch).and_then(|c| c.guild_id);
        Message {
            id,
            channel_id: ch,
            guild_id: guild,
            author: self.user(author),
            content: content.into(),
            timestamp: iso(id.timestamp_ms() as i64),
            ..Default::default()
        }
    }
    fn push(&mut self, m: Message) -> Id {
        let id = m.id;
        let ch = m.channel_id;
        if let Some(c) = self.s.channels.get_mut(&ch) {
            c.last_message_id = Some(c.last_message_id.map_or(id, |l| l.max(id)));
        }
        self.s.messages.entry(ch).or_insert_with(|| ChannelMessages { has_more_before: false, ..Default::default() }).messages.push_back(m);
        id
    }
    fn say(&mut self, ch: Id, author: Id, ms: i64, content: &str) -> Id {
        let m = self.msg(ch, author, ms, content);
        self.push(m)
    }
    fn say_ast(&mut self, ch: Id, author: Id, ms: i64, content: &str, ast: Vec<Block>) -> Id {
        let id = self.say(ch, author, ms, content);
        self.ast.insert(id, ast);
        id
    }
    fn channel(&mut self, id: Id, guild: Option<Id>, kind: ChannelKind, name: &str, parent: Option<Id>, pos: i32) {
        self.s.channels.insert(
            id,
            Channel {
                id,
                kind,
                guild_id: guild,
                name: (!name.is_empty()).then(|| name.into()),
                parent_id: parent,
                position: pos,
                ..Default::default()
            },
        );
        if let Some(g) = guild {
            self.s.guild_channels.entry(g).or_default().push(id);
        }
    }
}

fn role(id: Id, name: &str, color: u32, hoist: bool, pos: i32) -> Role {
    Role { id, name: name.into(), color, hoist, position: pos, ..Default::default() }
}

fn emoji(id: Id, name: &str, animated: bool) -> Emoji {
    Emoji { id: Some(id), name: Some(name.into()), animated, ..Default::default() }
}

fn uni(e: &str) -> Emoji {
    Emoji { id: None, name: Some(e.into()), ..Default::default() }
}

fn reaction(e: Emoji, count: u32, me: bool) -> Reaction {
    Reaction { emoji: e, count, me, ..Default::default() }
}

fn media(path: &str, w: u32, h: u32) -> EmbedMedia {
    EmbedMedia {
        url: format!("https://example.com/{path}"),
        proxy_url: Some(format!("https://images-ext-1.discordapp.net/external/demo/{path}")),
        width: Some(w),
        height: Some(h),
    }
}

fn attachment(id: u64, ch: Id, name: &str, ct: &str, size: u64, wh: Option<(u32, u32)>) -> Attachment {
    Attachment {
        id: Id(id),
        filename: name.into(),
        content_type: Some(ct.into()),
        size,
        url: format!("https://cdn.discordapp.com/attachments/{ch}/{id}/{name}"),
        proxy_url: format!("https://media.discordapp.net/attachments/{ch}/{id}/{name}"),
        width: wh.map(|x| x.0),
        height: wh.map(|x| x.1),
        ..Default::default()
    }
}

const CHATTER: &[&str] = &[
    "anyone around?",
    "just pushed the fix, CI is green now",
    "lol yes",
    "that's what I thought too",
    "did the release notes go out yet?",
    "I'll take a look after lunch",
    "the new build feels way snappier",
    "has anyone tried it on Wayland with fractional scaling?",
    "works fine here on 1.5x",
    "brb",
    "ok back",
    "honestly the old client used 700 MB just idling",
    "gpu rendering ftw",
    "what font is that in the screenshot?",
    "Inter for UI, JetBrains Mono for code I think",
    "can someone review my PR when they get a chance",
    "approved 👍",
    "merged",
    "the theme file hot reloads, that's neat",
    "mocha forever",
    "latte is fine for daytime tbh",
    "no",
    "the virtual list handles 10k messages without breaking a sweat",
    "night all",
    "gm",
    "coffee first",
    "same",
    "does the voice stuff work yet?",
    "native voice is in progress, video stays in the web view",
    "makes sense, screen share is a whole other beast",
];

pub fn build() -> (Store, HashMap<Id, Vec<Block>>) {
    let now = crate::fmt::now_ms();
    let mut b = B { s: Store::default(), ast: HashMap::new(), seq: 0 };
    let me = User { id: ME, username: "robin".into(), global_name: Some("Robin".into()), discriminator: Some("0".into()), premium_type: Some(0), ..Default::default() };
    b.s.users.insert(ME, me.clone());
    b.s.me = me;
    b.s.status = Status::Online;
    b.s.session_id = Some("demo-session".into());
    b.s.presences.insert(ME, Presence { status: Status::Online, activities: vec![] });
    for (i, u) in USERS.iter().enumerate() {
        let id = uid(i);
        b.s.users.insert(
            id,
            User {
                id,
                username: u.0.into(),
                global_name: Some(u.1.into()),
                discriminator: Some("0".into()),
                // Alternate between "no avatar" (default) and an animated one.
                avatar: match i % 3 {
                    0 => Some(format!("a_demo{i}")),
                    1 => Some(format!("demo{i}")),
                    _ => None,
                },
                ..Default::default()
            },
        );
        let mut acts = vec![];
        if let Some(cs) = u.3 {
            acts.push(Activity { name: "Custom Status".into(), kind: 4, state: Some(cs.into()), ..Default::default() });
        }
        if i == 4 {
            acts.push(Activity { name: "Factorio".into(), kind: 0, ..Default::default() });
        }
        if i == 5 {
            acts.push(Activity { name: "Spotify".into(), kind: 2, details: Some("Mocha Nights".into()), ..Default::default() });
        }
        b.s.presences.insert(id, Presence { status: u.2, activities: acts });
    }
    b.s.users.insert(BOT, User { id: BOT, username: "corvid-bot".into(), global_name: Some("Corvid Bot".into()), bot: true, ..Default::default() });
    b.s.presences.insert(BOT, Presence { status: Status::Online, activities: vec![] });
    b.s.users.insert(SPAM, User { id: SPAM, username: "free_nitro_4u".into(), ..Default::default() });

    // ---- guilds ----------------------------------------------------------
    let guild = |id: Id, name: &str, icon: Option<&str>| Guild {
        id,
        name: name.into(),
        icon: icon.map(Into::into),
        owner_id: ALICE,
        ..Default::default()
    };
    let mut main = guild(G_MAIN, "Corvid Testing Server", Some("a_demoicon"));
    main.banner = Some("demobanner".into());
    main.roles = vec![
        role(G_MAIN, "@everyone", 0, false, 0),
        role(R_ADMIN, "Admin", 0xf38ba8, true, 4),
        role(R_MOD, "Moderator", 0xfab387, true, 3),
        role(R_CONTRIB, "Contributor", 0x89b4fa, false, 2),
        role(R_MEMBER, "Member", 0, false, 1),
    ];
    main.emojis = vec![emoji(E_CORVID, "corvid", false), emoji(E_PARTY, "party_blob", true), emoji(E_THINK, "thinking_hard", false)];
    main.premium_tier = 2;
    main.member_count = Some(USERS.len() as u32 + 2);
    main.system_channel_id = Some(CH_GENERAL);
    let mut rust = guild(G_RUST, "Rustaceans", Some("demorust"));
    rust.emojis = vec![emoji(E_FERRIS, "ferris", false)];
    let cat = guild(G_CAT, "Catppuccin", Some("democat"));
    let lab = guild(G_LAB, "Homelab Nerds", None);
    let run = guild(G_RUN, "Speedrunning Hub", Some("a_demorun"));
    // @everyone (role id = guild id) with Discord's default member permissions.
    let everyone_perms = everyone_perms();
    for mut g in [main, rust, cat, lab, run] {
        match g.roles.iter_mut().find(|r| r.id == g.id) {
            Some(r) => r.permissions = everyone_perms,
            None => g.roles.push(Role { permissions: everyone_perms, ..role(g.id, "@everyone", 0, false, 0) }),
        }
        b.s.guilds.insert(g.id, g);
    }
    b.s.guild_folders = vec![
        GuildFolder { id: None, name: None, color: None, guild_ids: vec![G_MAIN] },
        GuildFolder { id: Some(1), name: Some("Dev stuff".into()), color: Some(0x89b4fa), guild_ids: vec![G_RUST, G_CAT] },
        GuildFolder { id: None, name: None, color: None, guild_ids: vec![G_LAB] },
        GuildFolder { id: None, name: None, color: None, guild_ids: vec![G_RUN] },
    ];

    // ---- channels --------------------------------------------------------
    use ChannelKind::*;
    let (c_info, c_text, c_forums, c_voice) = (Id(10_100), Id(10_101), Id(10_102), Id(10_103));
    b.channel(c_info, Some(G_MAIN), Category, "Information", None, 0);
    b.channel(c_text, Some(G_MAIN), Category, "Text Channels", None, 1);
    b.channel(c_forums, Some(G_MAIN), Category, "Forums", None, 2);
    b.channel(c_voice, Some(G_MAIN), Category, "Voice Channels", None, 3);
    b.channel(CH_RULES, Some(G_MAIN), Text, "rules", Some(c_info), 0);
    b.channel(CH_ANN, Some(G_MAIN), Announcement, "announcements", Some(c_info), 1);
    b.channel(CH_GENERAL, Some(G_MAIN), Text, "general", Some(c_text), 0);
    b.channel(CH_OFFTOPIC, Some(G_MAIN), Text, "off-topic", Some(c_text), 1);
    b.channel(CH_DEV, Some(G_MAIN), Text, "dev", Some(c_text), 2);
    b.channel(CH_MEDIA, Some(G_MAIN), Text, "media", Some(c_text), 3);
    b.channel(CH_FORUM, Some(G_MAIN), Forum, "help-forum", Some(c_forums), 0);
    b.channel(CH_LOUNGE, Some(G_MAIN), Voice, "Lounge", Some(c_voice), 0);
    b.channel(CH_GAMING, Some(G_MAIN), Voice, "Gaming", Some(c_voice), 1);
    b.channel(CH_STAGE, Some(G_MAIN), Stage, "Town Hall", Some(c_voice), 2);
    b.channel(TH_RELEASE, Some(G_MAIN), PublicThread, "Release 0.2 planning", Some(CH_DEV), 0);
    b.channel(TH_GPUI, Some(G_MAIN), PublicThread, "GPUI port", Some(CH_DEV), 0);
    for id in [TH_RELEASE, TH_GPUI] {
        if let Some(c) = b.s.channels.get_mut(&id) {
            c.thread_metadata = Some(ThreadMetadata::default());
            c.message_count = Some(12);
        }
    }
    if let Some(c) = b.s.channels.get_mut(&CH_GENERAL) {
        c.topic = Some("General chat about corvid. Be nice. **No spoilers** without ||tags||.".into());
    }
    if let Some(c) = b.s.channels.get_mut(&CH_OFFTOPIC) {
        c.rate_limit_per_user = 10;
        c.topic = Some("Anything goes (10 s slowmode)".into());
    }
    if let Some(c) = b.s.channels.get_mut(&CH_RULES) {
        c.topic = Some("Read these first".into());
    }
    let mut ch_id = 11_000u64;
    let mut simple_guild = |b: &mut B, g: Id, names: &[&str], voice: &[&str]| {
        let cat = Id(ch_id);
        ch_id += 1;
        b.channel(cat, Some(g), Category, "Text Channels", None, 0);
        for (i, n) in names.iter().enumerate() {
            b.channel(Id(ch_id), Some(g), Text, n, Some(cat), i as i32);
            ch_id += 1;
        }
        let vcat = Id(ch_id);
        ch_id += 1;
        b.channel(vcat, Some(g), Category, "Voice", None, 1);
        for (i, n) in voice.iter().enumerate() {
            b.channel(Id(ch_id), Some(g), Voice, n, Some(vcat), i as i32);
            ch_id += 1;
        }
        cat
    };
    simple_guild(&mut b, G_RUST, &["beginners", "async", "gpui", "showcase"], &["Pairing"]);
    simple_guild(&mut b, G_CAT, &["general", "ports", "mocha-screenshots"], &[]);
    simple_guild(&mut b, G_LAB, &["general", "networking", "storage", "show-your-rack"], &["Rack talk"]);
    simple_guild(&mut b, G_RUN, &["general", "routes", "pbs"], &["Races"]);
    // DMs.
    b.channel(DM_ALICE, None, Dm, "", None, 0);
    b.channel(DM_BRAM, None, Dm, "", None, 0);
    b.channel(DM_GROUP, None, GroupDm, "Weekend plans", None, 0);
    b.channel(DM_BOT, None, Dm, "", None, 0);
    for (c, r) in [(DM_ALICE, vec![ALICE]), (DM_BRAM, vec![BRAM]), (DM_GROUP, vec![CASS, DANA, ELI]), (DM_BOT, vec![BOT])] {
        if let Some(ch) = b.s.channels.get_mut(&c) {
            ch.recipient_ids = r;
        }
        b.s.private_channels.push(c);
    }

    // ---- members ---------------------------------------------------------
    let mut members = HashMap::new();
    let mut add_member = |u: Id, roles: Vec<Id>, nick: Option<&str>| {
        members.insert(u, Member { user_id: u, roles, nick: nick.map(Into::into), ..Default::default() });
    };
    add_member(ME, vec![R_CONTRIB, R_MEMBER], None);
    add_member(ALICE, vec![R_ADMIN, R_MEMBER], None);
    add_member(BRAM, vec![R_MOD, R_MEMBER], Some("bram (mod)"));
    add_member(CASS, vec![R_MOD, R_MEMBER], None);
    add_member(KAI, vec![R_CONTRIB, R_MEMBER], None);
    add_member(BOT, vec![], None);
    for i in 0..USERS.len() {
        let u = uid(i);
        members.entry(u).or_insert(Member { user_id: u, roles: vec![R_MEMBER], ..Default::default() });
    }
    b.s.members.insert(G_MAIN, members);
    for g in [G_RUST, G_CAT, G_LAB, G_RUN] {
        let mut m = HashMap::new();
        for u in [ME, ALICE, BRAM, ELI, KAI, FERN] {
            m.insert(u, Member { user_id: u, ..Default::default() });
        }
        b.s.members.insert(g, m);
    }
    b.s.member_lists.insert(G_MAIN, member_list(&b.s, G_MAIN));

    // ---- relationships -----------------------------------------------------
    for (u, k) in [
        (ALICE, RelationshipKind::Friend),
        (BRAM, RelationshipKind::Friend),
        (DANA, RelationshipKind::Friend),
        (ELI, RelationshipKind::Friend),
        (FERN, RelationshipKind::Friend),
        (Id(110), RelationshipKind::Friend),
        (GUS, RelationshipKind::Incoming),
        (HANA, RelationshipKind::Outgoing),
        (SPAM, RelationshipKind::Blocked),
    ] {
        b.s.relationships.insert(u, Relationship { user_id: u, kind: k, nickname: None });
    }

    // ---- history: #general ---------------------------------------------------
    let start = now - 3 * 86_400_000;
    let crafted_start = now - 100 * 60_000;
    let authors = [ALICE, BRAM, KAI, ELI, FERN, CASS, ME, IVO, DANA];
    let mut tms = start;
    let mut k = 0usize;
    while tms < crafted_start {
        let a = authors[(k / 3 + k / 7) % authors.len()];
        b.say(CH_GENERAL, a, tms, CHATTER[(k * 7) % CHATTER.len()]);
        k += 1;
        // Bursts with gaps: most within a minute, some hours apart.
        tms += match k % 11 {
            0 => 3 * 3_600_000,
            5 => 25 * 60_000,
            _ => 40_000 + (k as i64 % 5) * 15_000,
        };
    }
    if let Some(c) = b.s.messages.get_mut(&CH_GENERAL) {
        c.has_more_before = true;
    }
    crafted(&mut b, crafted_start);

    // Other channels get a little history.
    let mut tt = now - 6 * 3_600_000;
    for (i, ch) in [CH_OFFTOPIC, CH_DEV, CH_MEDIA, CH_ANN, CH_RULES, TH_RELEASE, TH_GPUI].into_iter().enumerate() {
        for j in 0..(8 + i * 3) {
            b.say(ch, authors[(i + j) % authors.len()], tt, CHATTER[(i * 5 + j * 3) % CHATTER.len()]);
            tt += 90_000;
        }
    }
    let ann = b.say_ast(
        CH_ANN,
        ALICE,
        now - 30 * 60_000,
        "@everyone corvid 0.2 is out!",
        vec![p(vec![Inline::Everyone, t(" corvid "), Inline::Bold(vec![t("0.2")]), t(" is out! Changelog in "), Inline::ChannelMention(CH_DEV), t(".")])],
    );
    if let Some(m) = b.s.messages.get_mut(&CH_ANN).and_then(|c| c.messages.iter_mut().find(|m| m.id == ann)) {
        m.mention_everyone = true;
    }
    b.say(TH_GPUI, KAI, now - 20 * 60_000, "list virtualization is in, scrolling 10k messages at 120 fps");
    // Forum posts.
    if let Some(f) = b.s.channels.get_mut(&CH_FORUM) {
        f.topic = Some("Ask for help with corvid here. One question per post.".into());
        f.available_tags = vec![
            ForumTag { id: Id(10_090), name: "Question".into(), emoji_name: Some("\u{2753}".into()), ..Default::default() },
            ForumTag { id: Id(10_091), name: "Bug".into(), emoji_name: Some("\u{1F41B}".into()), ..Default::default() },
            ForumTag { id: Id(10_092), name: "Solved".into(), ..Default::default() },
        ];
    }
    for (i, (id, title, owner, tags, text, mins)) in [
        (Id(10_080), "Voice cuts out after a few minutes on PipeWire", DANA, vec![Id(10_091)], "After ~5 minutes in a call everyone hears me robotic. **PipeWire 1.6**, Artix, no Bluetooth.", 15i64),
        (Id(10_081), "How do I move my token from the old web build?", ALICE, vec![Id(10_090), Id(10_092)], "I logged in with the CEF build before. Do I need to log in again in the native one?", 90),
        (Id(10_082), "Fractional scaling makes text blurry", KAI, vec![Id(10_090)], "1.25x on Hyprland. Images are sharp but text looks soft.", 60 * 26),
    ]
    .into_iter()
    .enumerate()
    {
        b.channel(id, Some(G_MAIN), PublicThread, title, Some(CH_FORUM), i as i32);
        if let Some(c) = b.s.channels.get_mut(&id) {
            c.thread_metadata = Some(ThreadMetadata::default());
            c.message_count = Some(3 + i as u32 * 7);
            c.owner_id = Some(owner);
            c.applied_tags = tags;
        }
        b.say(id, owner, now - mins * 60_000, text);
    }
    // DMs.
    b.say(DM_ALICE, ALICE, now - 50 * 60_000, "hey! did you see the native build?");
    b.say(DM_ALICE, ME, now - 49 * 60_000, "yes, it's ridiculously fast");
    b.say(DM_ALICE, ALICE, now - 5 * 60_000, "want to test voice later?");
    b.say(DM_ALICE, ALICE, now - 4 * 60_000, "I'll be in the Lounge around 8");
    b.say(DM_BRAM, BRAM, now - 26 * 3_600_000, "thanks for the review!");
    b.say(DM_GROUP, CASS, now - 3 * 3_600_000, "so, hiking on saturday?");
    b.say(DM_GROUP, DANA, now - 3 * 3_600_000 + 60_000, "I'm in");
    b.say(DM_GROUP, ELI, now - 2 * 3_600_000, "only if there's coffee at the top ☕");
    b.say(DM_BOT, BOT, now - 72 * 3_600_000, "Welcome to corvid! Type /help for commands.");
    for (gi, g) in [G_RUST, G_CAT, G_LAB, G_RUN].into_iter().enumerate() {
        let chans: Vec<Id> = b.s.guild_channels[&g].iter().copied().filter(|c| b.s.channels[c].kind == Text).collect();
        for (ci, c) in chans.into_iter().enumerate() {
            for j in 0..6 {
                b.say(c, authors[(gi + ci + j) % authors.len()], now - (8 - j as i64) * 3_600_000 - ci as i64 * 1000, CHATTER[(gi * 3 + ci + j * 5) % CHATTER.len()]);
            }
        }
    }

    // ---- read states ---------------------------------------------------------
    let all: Vec<Id> = b.s.channels.keys().copied().collect();
    for c in all {
        let last = b.s.channels[&c].last_message_id;
        b.s.read_states.insert(c, ReadState { last_message_id: last, mention_count: 0 });
    }
    // #general: the last 7 messages are new.
    let gen_ids: Vec<Id> = b.s.messages[&CH_GENERAL].messages.iter().map(|m| m.id).collect();
    b.s.read_states.insert(CH_GENERAL, ReadState { last_message_id: Some(gen_ids[gen_ids.len() - 8]), mention_count: 1 });
    // unread with/without mentions elsewhere
    let unread = |b: &mut B, c: Id, mentions: u32| {
        let msgs = &b.s.messages[&c].messages;
        let before = msgs.get(msgs.len().saturating_sub(3)).map(|m| m.id);
        b.s.read_states.insert(c, ReadState { last_message_id: before, mention_count: mentions });
    };
    unread(&mut b, CH_OFFTOPIC, 0);
    unread(&mut b, CH_ANN, 1);
    unread(&mut b, TH_GPUI, 0);
    unread(&mut b, DM_ALICE, 2);
    unread(&mut b, DM_GROUP, 0);
    let lab_first = b.s.guild_channels[&G_LAB].iter().copied().find(|c| b.s.channels[c].kind == Text).unwrap();
    unread(&mut b, lab_first, 0);
    let rust_first = b.s.guild_channels[&G_RUST].iter().copied().find(|c| b.s.channels[c].kind == Text).unwrap();
    unread(&mut b, rust_first, 3);
    let run_first = b.s.guild_channels[&G_RUN].iter().copied().find(|c| b.s.channels[c].kind == Text).unwrap();
    unread(&mut b, run_first, 0);

    // ---- settings: mutes, collapsed ----------------------------------------
    b.s.guild_settings.insert(G_RUN, GuildNotifySettings { muted: true, ..Default::default() });
    let mut main_settings = GuildNotifySettings::default();
    main_settings.muted_channels.insert(CH_MEDIA);
    b.s.guild_settings.insert(G_MAIN, main_settings);

    // ---- voice ---------------------------------------------------------------
    let mut vs = HashMap::new();
    let mut voice = |u: Id, ch: Id, f: fn(&mut VoiceState)| {
        let mut v = VoiceState { guild_id: Some(G_MAIN), channel_id: Some(ch), user_id: u, session_id: format!("s{u}"), ..Default::default() };
        f(&mut v);
        vs.insert(u, v);
    };
    voice(BRAM, CH_LOUNGE, |_| {});
    voice(DANA, CH_LOUNGE, |v| v.self_mute = true);
    voice(ELI, CH_LOUNGE, |v| {
        v.self_mute = true;
        v.self_deaf = true
    });
    voice(FERN, CH_LOUNGE, |v| v.self_stream = Some(true));
    voice(IVO, CH_GAMING, |v| v.self_video = true);
    b.s.voice_states.insert(G_MAIN, vs);

    // ---- typing ---------------------------------------------------------------
    refresh_typing(&mut b.s);

    (b.s, b.ast)
}

/// Demo typers in #general (typing expires after 10 s; the UI refreshes it).
pub fn refresh_typing(s: &mut Store) {
    let now = crate::fmt::now_ms() as u64;
    let t = s.typing.entry(CH_GENERAL).or_default();
    t.insert(ALICE, now);
    t.insert(KAI, now);
}

/// Discord's default member permissions (for @everyone).
pub fn everyone_perms() -> u64 {
    use corvid_discord::model::perms::*;
    VIEW_CHANNEL | SEND_MESSAGES | READ_MESSAGE_HISTORY | ADD_REACTIONS | EMBED_LINKS | ATTACH_FILES | USE_EXTERNAL_EMOJIS
        | USE_EXTERNAL_STICKERS | CONNECT | SPEAK | USE_VAD | STREAM | SEND_MESSAGES_IN_THREADS | CREATE_INSTANT_INVITE
}

pub fn member_list(s: &Store, g: Id) -> MemberList {
    let guild = &s.guilds[&g];
    let members = &s.members[&g];
    let mut hoisted: Vec<&Role> = guild.roles.iter().filter(|r| r.hoist).collect();
    hoisted.sort_by_key(|r| std::cmp::Reverse(r.position));
    let status = |u: &Id| s.presences.get(u).map(|p| p.status).unwrap_or_default();
    let online = |u: &Id| !matches!(status(u), Status::Offline | Status::Invisible);
    let mut placed = HashSet::new();
    let mut items = vec![];
    let name = |u: &Id| s.display_name(Some(g), *u).to_lowercase();
    for r in hoisted {
        let mut us: Vec<Id> = members.values().filter(|m| m.roles.contains(&r.id) && online(&m.user_id) && !placed.contains(&m.user_id)).map(|m| m.user_id).collect();
        if us.is_empty() {
            continue;
        }
        us.sort_by_key(|u| name(u));
        items.push(MemberListItem::Group { id: r.id.to_string(), count: us.len() as u32 });
        for u in us {
            placed.insert(u);
            items.push(MemberListItem::Member(u));
        }
    }
    let mut on: Vec<Id> = members.keys().copied().filter(|u| online(u) && !placed.contains(u)).collect();
    on.sort_by_key(|u| name(u));
    let mut off: Vec<Id> = members.keys().copied().filter(|u| !online(u)).collect();
    off.sort_by_key(|u| name(u));
    let online_count = (members.len() - off.len()) as u32;
    if !on.is_empty() {
        items.push(MemberListItem::Group { id: "online".into(), count: on.len() as u32 });
        items.extend(on.into_iter().map(MemberListItem::Member));
    }
    if !off.is_empty() {
        items.push(MemberListItem::Group { id: "offline".into(), count: off.len() as u32 });
        items.extend(off.into_iter().map(MemberListItem::Member));
    }
    MemberList { items, online_count, member_count: members.len() as u32, ..Default::default() }
}

/// The hand-built tail of #general: one message per feature.
fn crafted(b: &mut B, t0: i64) {
    let ch = CH_GENERAL;
    let mut tm = t0;
    macro_rules! next {
        ($d:expr) => {{
            tm += $d * 60_000;
            tm
        }};
    }
    // System: join.
    let mut m = b.msg(ch, IVO, next!(1), "");
    m.kind = 7;
    b.push(m);
    // Boost.
    let mut m = b.msg(ch, KAI, next!(1), "");
    m.kind = 8;
    b.push(m);
    // Bold / italic / underline / strike, continuation grouping.
    let first = b.say_ast(
        ch,
        ALICE,
        next!(2),
        "Morning! Has anyone tried the new **native** client?",
        vec![p(vec![t("Morning! Has anyone tried the new "), Inline::Bold(vec![t("native")]), t(" client?")])],
    );
    b.say_ast(
        ch,
        ALICE,
        tm + 20_000,
        "It renders *everything* on the __GPU__ now, ~~no Chromium~~ (well, almost).",
        vec![p(vec![
            t("It renders "),
            Inline::Italic(vec![t("everything")]),
            t(" on the "),
            Inline::Underline(vec![t("GPU")]),
            t(" now, "),
            Inline::Strike(vec![t("no Chromium")]),
            t(" (well, "),
            Inline::Bold(vec![Inline::Italic(vec![t("almost")])]),
            t(")."),
        ])],
    );
    // Reply with ping to me → our mention highlight.
    let mut m = b.msg(ch, BRAM, next!(1), "<@100> yes! it's *so* much faster");
    m.kind = 19;
    m.mentions = vec![b.user(ME)];
    let refm = b.s.messages[&ch].messages.iter().find(|x| x.id == first).cloned();
    m.message_reference = Some(MessageReference { kind: 0, message_id: Some(first), channel_id: Some(ch), guild_id: Some(G_MAIN) });
    m.referenced_message = refm.map(Box::new);
    m.reactions = vec![reaction(uni("🔥"), 4, true), reaction(emoji(E_PARTY, "party_blob", true), 2, false), reaction(uni("👍"), 1, false)];
    let id = b.push(m);
    b.ast.insert(id, vec![p(vec![Inline::UserMention(ME), t(" yes! it's "), Inline::Italic(vec![t("so")]), t(" much faster")])]);
    // Code block + inline code.
    b.say_ast(
        ch,
        KAI,
        next!(3),
        "```rust\nfn main() {\n    println!(\"hello from corvid\");\n}\n```",
        vec![
            p(vec![t("the whole app starts with "), Inline::Code("gpui_platform::application()".into()), t(":")]),
            Block::CodeBlock {
                lang: Some("rust".into()),
                code: "fn main() {\n    let app = gpui_platform::application();\n    app.run(|cx| {\n        corvid_native::open(cx);\n    });\n}".into(),
            },
        ],
    );
    // Links.
    b.say_ast(
        ch,
        ELI,
        next!(1),
        "docs: https://github.com/zed-industries/zed and [the GPUI book](https://gpui.rs)",
        vec![p(vec![
            t("docs: "),
            Inline::Link { url: "https://github.com/zed-industries/zed".into(), label: None, suppress_embed: false },
            t(" and "),
            Inline::Link { url: "https://gpui.rs".into(), label: Some(vec![t("the GPUI book")]), suppress_embed: true },
        ])],
    );
    // Quote, headings, subtext, lists.
    b.say_ast(
        ch,
        FERN,
        next!(2),
        "> quote",
        vec![
            Block::Quote(vec![
                p(vec![t("Any sufficiently advanced client is indistinguishable from the official one.")]),
                p(vec![Inline::Italic(vec![t("— someone, probably")])]),
            ]),
            p(vec![t("agreed")]),
        ],
    );
    b.say_ast(
        ch,
        ALICE,
        next!(2),
        "# Release notes",
        vec![
            Block::Heading(1, vec![t("Release notes")]),
            Block::Heading(2, vec![t("corvid 0.2")]),
            Block::List {
                ordered: false,
                start: 1,
                items: vec![
                    vec![p(vec![t("Native GPU UI ("), Inline::Bold(vec![t("GPUI")]), t(")")])],
                    vec![
                        p(vec![t("Login")]),
                        Block::List { ordered: false, start: 1, items: vec![vec![p(vec![t("QR code")])], vec![p(vec![t("email + password + 2FA")])]] },
                    ],
                    vec![p(vec![t("Secure token storage")])],
                ],
            },
            Block::Heading(3, vec![t("Upgrade steps")]),
            Block::List {
                ordered: true,
                start: 1,
                items: vec![vec![p(vec![t("Update the package")])], vec![p(vec![t("Log in once")])], vec![p(vec![t("Enjoy")])]],
            },
            Block::Subtext(vec![t("Video and screen share still open the web view.")]),
        ],
    );
    // Spoiler.
    b.say_ast(
        ch,
        DANA,
        next!(1),
        "the ending: ||the crow was the client all along||",
        vec![p(vec![t("the ending: "), Inline::Spoiler(vec![t("the crow was the client all along")]), t(" 😱")])],
    );
    // Mentions of all kinds.
    b.say_ast(
        ch,
        CASS,
        next!(2),
        "<@&5003> please check <#10012>, cc <@101>",
        vec![p(vec![
            Inline::RoleMention(R_CONTRIB),
            t(" please check "),
            Inline::ChannelMention(CH_DEV),
            t(", cc "),
            Inline::UserMention(ALICE),
            t(" and "),
            Inline::Here,
        ])],
    );
    // Custom + unicode emoji inline.
    b.say_ast(
        ch,
        KAI,
        next!(1),
        "this is great <:corvid:7001> <a:party_blob:7002> 🎉",
        vec![p(vec![
            t("this is great "),
            Inline::CustomEmoji { id: E_CORVID, name: "corvid".into(), animated: false },
            t(" "),
            Inline::CustomEmoji { id: E_PARTY, name: "party_blob".into(), animated: true },
            t(" "),
            Inline::Emoji("🎉".into()),
            t(" and it wraps nicely across lines when the text keeps going and going so we can see inline emoji flow "),
            Inline::CustomEmoji { id: E_THINK, name: "thinking_hard".into(), animated: false },
            t(" inside a long paragraph."),
        ])],
    );
    // Jumbo.
    b.say_ast(
        ch,
        BRAM,
        tm + 15_000,
        "<a:party_blob:7002> <:corvid:7001> 🎉",
        vec![p(vec![
            Inline::CustomEmoji { id: E_PARTY, name: "party_blob".into(), animated: true },
            t(" "),
            Inline::CustomEmoji { id: E_CORVID, name: "corvid".into(), animated: false },
            t(" "),
            Inline::Emoji("🎉".into()),
        ])],
    );
    // Timestamps (all styles) + slash command.
    let unix = (t0 / 1000) + 86_400 + 3600;
    let mut ts = vec![t("meeting: ")];
    for (i, st) in ['t', 'T', 'd', 'D', 'f', 'F', 'R'].into_iter().enumerate() {
        if i > 0 {
            ts.push(t(" · "));
        }
        ts.push(Inline::Timestamp { unix, style: st });
    }
    b.say_ast(ch, ALICE, next!(2), "meeting: <t:...>", vec![p(ts), p(vec![t("run "), Inline::SlashCommand { name: "remind".into(), id: Id(9_001) }, t(" to get a ping"), Inline::LineBreak, t("(that was a line break)")])]);
    // Images.
    let mut m = b.msg(ch, FERN, next!(3), "new wallpaper");
    m.attachments = vec![attachment(30_001, ch, "mocha-wallpaper.png", "image/png", 2_400_000, Some((1920, 1080)))];
    b.push(m);
    let mut m = b.msg(ch, FERN, tm + 30_000, "");
    m.attachments = vec![
        attachment(30_002, ch, "rack-front.jpg", "image/jpeg", 800_000, Some((800, 1200))),
        attachment(30_003, ch, "rack-back.jpg", "image/jpeg", 760_000, Some((1200, 800))),
        attachment(30_004, ch, "SPOILER_cable-mess.jpg", "image/jpeg", 500_000, Some((1000, 1000))),
    ];
    b.push(m);
    let mut m = b.msg(ch, IVO, next!(1), "the reaction gif");
    m.attachments = vec![attachment(30_005, ch, "celebrate.gif", "image/gif", 900_000, Some((320, 240)))];
    m.reactions = vec![reaction(emoji(E_CORVID, "corvid", false), 3, true)];
    b.push(m);
    // Video / audio / file / voice message.
    let mut m = b.msg(ch, ELI, next!(2), "screen recording of the scroll test");
    m.attachments = vec![
        attachment(30_006, ch, "scroll-test.mp4", "video/mp4", 14_200_000, Some((1280, 720))),
        attachment(30_007, ch, "standup.ogg", "audio/ogg", 1_100_000, None),
        attachment(30_008, ch, "corvid-0.2.0-x86_64.tar.zst", "application/zstd", 38_000_000, None),
    ];
    b.push(m);
    // Embeds: rich.
    let mut m = b.msg(ch, BOT, next!(2), "");
    m.webhook_id = None;
    m.embeds = vec![Embed {
        kind: Some("rich".into()),
        title: Some("Build #482 passed".into()),
        url: Some("https://ci.example.com/build/482".into()),
        description: Some("All **214** tests passed on `main` in 3m 12s.".into()),
        color: Some(0xa6e3a1),
        author: Some(EmbedAuthor { name: "corvid CI".into(), url: None, icon_url: None, proxy_icon_url: Some("https://images-ext-1.discordapp.net/external/demo/ci-icon.png".into()) }),
        fields: vec![
            EmbedField { name: "Branch".into(), value: "main".into(), inline: true },
            EmbedField { name: "Commit".into(), value: "`4dd09e4`".into(), inline: true },
            EmbedField { name: "Duration".into(), value: "3m 12s".into(), inline: true },
            EmbedField { name: "Changes".into(), value: "native: non-panicking fallbacks for markdown + permissions".into(), inline: false },
        ],
        thumbnail: Some(media("ci-thumb.png", 80, 80)),
        footer: Some(EmbedFooter { text: "corvid CI".into(), icon_url: None, proxy_icon_url: Some("https://images-ext-1.discordapp.net/external/demo/ci-footer.png".into()) }),
        timestamp: Some(iso(tm)),
        ..Default::default()
    }];
    b.push(m);
    // Link embed with image, YouTube video, gifv.
    let mut m = b.msg(ch, KAI, next!(1), "https://example.com/blog/gpui-in-practice");
    m.embeds = vec![Embed {
        kind: Some("article".into()),
        title: Some("GPUI in practice: building a chat client".into()),
        url: Some("https://example.com/blog/gpui-in-practice".into()),
        description: Some("How a retained-mode-ish immediate GPU UI keeps a chat app at 120 fps.".into()),
        provider: Some(EmbedProvider { name: Some("example.com".into()), url: None }),
        color: Some(0x89b4fa),
        image: Some(media("blog-hero.png", 1200, 630)),
        ..Default::default()
    }];
    b.push(m);
    let mut m = b.msg(ch, BRAM, next!(1), "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    m.embeds = vec![Embed {
        kind: Some("video".into()),
        title: Some("A totally normal video".into()),
        url: Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()),
        provider: Some(EmbedProvider { name: Some("YouTube".into()), url: Some("https://www.youtube.com".into()) }),
        author: Some(EmbedAuthor { name: "Some Channel".into(), ..Default::default() }),
        color: Some(0xff0000),
        thumbnail: Some(media("yt-thumb.jpg", 1280, 720)),
        video: Some(EmbedMedia { url: "https://www.youtube.com/embed/dQw4w9WgXcQ".into(), proxy_url: None, width: Some(1280), height: Some(720) }),
        ..Default::default()
    }];
    b.push(m);
    let mut m = b.msg(ch, DANA, next!(1), "https://tenor.com/view/crow-dance");
    m.embeds = vec![Embed {
        kind: Some("gifv".into()),
        url: Some("https://tenor.com/view/crow-dance".into()),
        provider: Some(EmbedProvider { name: Some("Tenor".into()), url: None }),
        thumbnail: Some(media("crow-dance.gif", 300, 220)),
        video: Some(EmbedMedia { url: "https://media.tenor.com/crow.mp4".into(), proxy_url: Some("https://images-ext-1.discordapp.net/external/demo/crow-dance.gif".into()), width: Some(300), height: Some(220) }),
        ..Default::default()
    }];
    b.push(m);
    let mut m = b.msg(ch, CASS, next!(1), "https://example.com/pic.png");
    m.embeds = vec![Embed { kind: Some("image".into()), url: Some("https://example.com/pic.png".into()), thumbnail: Some(media("pic.png", 640, 480)), ..Default::default() }];
    b.push(m);
    // Sticker.
    let mut m = b.msg(ch, HANA, next!(2), "");
    m.sticker_items = vec![StickerItem { id: Id(8_001), name: "Wave".into(), format_type: 1 }];
    b.push(m);
    // Forward.
    let mut m = b.msg(ch, ALICE, next!(1), "");
    m.message_reference = Some(MessageReference { kind: 1, message_id: Some(Id(1)), channel_id: Some(CH_ANN), guild_id: Some(G_MAIN) });
    m.message_snapshots = vec![MessageSnapshotWrap {
        message: MessageSnapshot {
            content: "corvid 0.2 is out! Changelog in #dev.".into(),
            timestamp: Some(iso(tm - 3_600_000)),
            ..Default::default()
        },
    }];
    b.push(m);
    // Pin + thread created.
    let mut m = b.msg(ch, ALICE, next!(1), "");
    m.kind = 6;
    b.push(m);
    let mut m = b.msg(ch, KAI, next!(1), "GPUI port");
    m.kind = 18;
    m.thread = b.s.channels.get(&TH_GPUI).cloned().map(Box::new);
    b.push(m);
    // MessageLogger: deleted + edited.
    let mut m = b.msg(ch, DANA, next!(2), "oops, wrong channel, ignore this");
    m.local.deleted_at = Some(tm + 40_000);
    b.push(m);
    let mut m = b.msg(ch, ELI, next!(1), "the build takes 45 seconds on my machine");
    m.edited_timestamp = Some(iso(tm + 120_000));
    m.local.edits = vec![("the build takes 4 minutes".into(), tm), ("the build takes 45 minutes".into(), tm + 60_000)];
    b.push(m);
    // Bot.
    let mut m = b.msg(ch, BOT, next!(1), "Reminder: standup in 10 minutes.");
    m.webhook_id = Some(Id(4_242));
    b.push(m);
    // Own messages: sent, then pending, then failed.
    b.say(ch, ME, next!(1), "nice, I'll try voice tonight");
    let mut m = b.msg(ch, ME, tm + 20_000, "this one is still sending…");
    m.local.pending = true;
    b.push(m);
    let mut m = b.msg(ch, ME, tm + 40_000, "and this one failed to send");
    m.local.failed = true;
    b.push(m);
    b.say(ch, ALICE, next!(1), "see you in the Lounge 🎧");
}

/// Older history for the demo's "load more" (generated deterministically).
pub fn older_batch(s: &Store, channel: Id, first: &Message, n: usize) -> Vec<Message> {
    let authors = [ALICE, BRAM, KAI, ELI, FERN, CASS, ME, IVO];
    let mut out = Vec::with_capacity(n);
    let mut tms = first.created_ms() as i64;
    let guild = s.channels.get(&channel).and_then(|c| c.guild_id);
    for i in 0..n {
        tms -= 45_000 + (i as i64 % 7) * 20_000 + if i % 13 == 0 { 2 * 3_600_000 } else { 0 };
        let a = authors[(i / 3 + (tms / 1000) as usize) % authors.len()];
        let id = Id(Id::from_timestamp_ms(tms as u64).0 + (i as u64 % 4096));
        out.push(Message {
            id,
            channel_id: channel,
            guild_id: guild,
            author: s.users.get(&a).cloned().unwrap_or_default(),
            content: format!("{} (older #{})", CHATTER[(i * 11 + (tms as usize / 7)) % CHATTER.len()], i),
            timestamp: iso(tms),
            ..Default::default()
        });
    }
    out
}

/// Demo: someone answers our message.
pub fn auto_reply(s: &Store, channel: Id, content: &str) -> Option<(Id, String)> {
    let c = s.channels.get(&channel)?;
    let user = match c.kind {
        ChannelKind::Dm => *c.recipient_ids.first()?,
        ChannelKind::GroupDm => *c.recipient_ids.first()?,
        _ => ALICE,
    };
    if user == BOT {
        return Some((user, "Beep boop. Demo mode: nothing leaves this machine.".into()));
    }
    let lower = content.to_lowercase();
    let reply = if lower.contains("voice") {
        "voice works natively here, join the Lounge!"
    } else if lower.contains('?') {
        "good question, no idea 😅"
    } else if content.len() > 80 {
        "tl;dr? 😄"
    } else {
        ["nice", "haha", "agreed", "👀", "true"][content.len() % 5]
    };
    Some((user, reply.into()))
}

#[allow(dead_code)]
pub fn message_count(s: &Store) -> usize {
    s.messages.values().map(|c| c.messages.len()).sum()
}

#[allow(dead_code)]
fn _assert_vecdeque(_: VecDeque<Message>) {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn demo_store_is_consistent() {
        let (s, ast) = build();
        assert!(s.guilds.len() >= 5);
        assert!(s.messages[&CH_GENERAL].messages.len() > 100);
        // ids are strictly increasing within each channel
        for cm in s.messages.values() {
            let ids: Vec<Id> = cm.messages.iter().map(|m| m.id).collect();
            assert!(ids.windows(2).all(|w| w[0] < w[1]), "unsorted ids");
        }
        assert!(!ast.is_empty());
        let rail = s.guild_rail();
        assert!(rail.iter().any(|f| f.guild_ids.len() == 2));
        assert!(s.voice_members(CH_LOUNGE).len() == 4);
        assert!(s.is_unread(CH_OFFTOPIC));
        assert!(s.guild_unread(G_LAB));
        assert!(!s.guild_unread(G_RUN)); // muted
    }
    #[test]
    fn older_batch_is_older() {
        let (s, _) = build();
        let first = s.messages[&CH_GENERAL].messages.front().unwrap().clone();
        let older = older_batch(&s, CH_GENERAL, &first, 50);
        assert_eq!(older.len(), 50);
        assert!(older.iter().all(|m| m.id < first.id));
        assert!(older.windows(2).all(|w| w[0].id > w[1].id));
    }
}
