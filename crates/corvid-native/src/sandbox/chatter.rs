//! Simulated other users: message kinds to inject (text, mentions, images,
//! embeds, replies, forwards, stickers, ...) and the chatter that posts,
//! types, reacts, edits, deletes and changes presence on its own.
// SPDX-License-Identifier: MIT

use super::server::Server;
use corvid_discord::model::*;
use corvid_discord::{Event, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgKind {
    Text,
    Mention,
    Image,
    Embed,
    Code,
    Long,
    Reply,
    Forward,
    Sticker,
    Emoji,
}

impl MsgKind {
    pub const ALL: [MsgKind; 10] = [MsgKind::Text, MsgKind::Mention, MsgKind::Image, MsgKind::Embed, MsgKind::Code, MsgKind::Long, MsgKind::Reply, MsgKind::Forward, MsgKind::Sticker, MsgKind::Emoji];

    pub fn name(self) -> &'static str {
        match self {
            MsgKind::Text => "text",
            MsgKind::Mention => "mention",
            MsgKind::Image => "image",
            MsgKind::Embed => "embed",
            MsgKind::Code => "code",
            MsgKind::Long => "long",
            MsgKind::Reply => "reply",
            MsgKind::Forward => "forward",
            MsgKind::Sticker => "sticker",
            MsgKind::Emoji => "emoji",
        }
    }

    pub fn parse(s: &str) -> Option<MsgKind> {
        MsgKind::ALL.into_iter().find(|k| k.name() == s)
    }
}

const LINES: &[&str] = &[
    "anyone around?",
    "just pushed the fix, CI is green now",
    "lol yes",
    "that's what I thought too",
    "I'll take a look after lunch",
    "the new build feels way snappier",
    "works fine here on 1.5x",
    "brb",
    "ok back",
    "gpu rendering ftw",
    "can someone review my PR when they get a chance",
    "approved",
    "merged",
    "the theme file hot reloads, that's neat",
    "mocha forever",
    "no",
    "gm",
    "coffee first",
    "same",
    "does scrolling still jump when you load older messages?",
    "try jumping to a reply from yesterday",
    "this channel moves fast today",
];

/// Users that can chatter in `ch`: members (guild) or recipients (DM),
/// never us, never bots.
pub fn speakers(s: &Store, ch: Id) -> Vec<Id> {
    let me = s.me.id;
    let Some(c) = s.channels.get(&ch) else { return vec![] };
    let mut v: Vec<Id> = match c.guild_id {
        Some(g) => s.members.get(&g).map(|m| m.keys().copied().collect()).unwrap_or_default(),
        None => c.recipient_ids.clone(),
    };
    v.retain(|u| *u != me && !s.users.get(u).is_some_and(|u| u.bot));
    v.sort();
    v
}

/// Text channels / threads / DMs messages can be posted in.
pub fn postable(s: &Store) -> Vec<Id> {
    let mut v: Vec<Id> = s
        .channels
        .values()
        .filter(|c| {
            matches!(c.kind, ChannelKind::Text | ChannelKind::Announcement | ChannelKind::Dm | ChannelKind::GroupDm)
                || c.kind.is_thread() && !c.thread_metadata.as_ref().is_some_and(|t| t.archived)
        })
        .map(|c| c.id)
        .collect();
    v.sort();
    v
}

/// Build (don't post) a message of `kind` by `author` in `ch`.
pub fn make(srv: &mut Server, s: &Store, ch: Id, author: Id, kind: MsgKind, text: Option<&str>) -> Message {
    let me = s.me.id;
    let line = |srv: &mut Server| LINES[srv.below(LINES.len())].to_owned();
    let text = text.map(str::to_owned);
    match kind {
        MsgKind::Text => {
            let t = text.unwrap_or_else(|| line(srv));
            srv.compose(s, ch, author, &t)
        }
        MsgKind::Mention => {
            let t = text.unwrap_or_else(|| ["can you check this?", "ping", "you around?", "thoughts?"][srv.below(4)].to_owned());
            srv.compose(s, ch, author, &format!("<@{me}> {t}"))
        }
        MsgKind::Image => {
            let mut m = srv.compose(s, ch, author, text.as_deref().unwrap_or(""));
            let (w, h) = [(1280, 720), (600, 900), (512, 512), (1600, 300)][srv.below(4)];
            let name = format!("sandbox-{}.png", m.id);
            m.attachments = vec![Attachment {
                id: Id(m.id.0 + 1),
                filename: name.clone(),
                content_type: Some("image/png".into()),
                size: 123_456,
                url: format!("https://cdn.discordapp.com/attachments/{ch}/{}/{name}", m.id),
                proxy_url: format!("https://media.discordapp.net/attachments/{ch}/{}/{name}", m.id),
                width: Some(w),
                height: Some(h),
                ..Default::default()
            }];
            m
        }
        MsgKind::Embed => {
            let mut m = srv.compose(s, ch, author, text.as_deref().unwrap_or("https://example.com/sandbox"));
            let n = m.id.0 % 1000;
            m.embeds = vec![Embed {
                kind: Some("rich".into()),
                title: Some(format!("Sandbox embed {n}")),
                url: Some("https://example.com/sandbox".into()),
                description: Some("An injected embed with **markdown**, a field or two and an image.".into()),
                color: Some(0xcba6f7),
                fields: vec![EmbedField { name: "Field".into(), value: "value".into(), inline: true }, EmbedField { name: "Other".into(), value: "`code`".into(), inline: true }],
                image: Some(EmbedMedia { url: format!("https://example.com/e{n}.png"), proxy_url: Some(format!("https://images-ext-1.discordapp.net/external/sandbox/e{n}.png")), width: Some(800), height: Some(400) }),
                author: Some(EmbedAuthor { name: "corvid sandbox".into(), ..Default::default() }),
                ..Default::default()
            }];
            m
        }
        MsgKind::Code => {
            let t = text.unwrap_or_else(|| "fn sandbox() -> bool {\n    true\n}".into());
            srv.compose(s, ch, author, &format!("```rust\n{t}\n```"))
        }
        MsgKind::Long => {
            let t = text.unwrap_or_else(|| {
                (0..6).map(|_| LINES[srv.below(LINES.len())]).collect::<Vec<_>>().join(". ") + ".\n\nAnd another paragraph so this one is tall: " + &"lorem ipsum dolor sit amet ".repeat(20)
            });
            srv.compose(s, ch, author, &t)
        }
        MsgKind::Reply => {
            let target = srv.latest_where(ch, |m| m.author.id != author && !m.is_system()).cloned();
            let t = text.unwrap_or_else(|| line(srv));
            let mut m = srv.compose(s, ch, author, &t);
            if let Some(r) = target {
                m.kind = 19;
                m.message_reference = Some(MessageReference { kind: 0, message_id: Some(r.id), channel_id: Some(ch), guild_id: m.guild_id });
                if r.author.id == me {
                    m.mentions.push(s.me.clone());
                }
                m.referenced_message = Some(Box::new(Message { referenced_message: None, ..r }));
            }
            m
        }
        MsgKind::Forward => {
            // The newest message elsewhere.
            let src = postable(s).into_iter().filter(|c| *c != ch).filter_map(|c| srv.latest_where(c, |m| !m.content.is_empty()).map(|m| (m.id, c))).max();
            match src.and_then(|(id, c)| srv.forward(s, c, id, ch, author)) {
                Some(m) => m,
                None => srv.compose(s, ch, author, "(nothing to forward)"),
            }
        }
        MsgKind::Sticker => {
            let mut m = srv.compose(s, ch, author, text.as_deref().unwrap_or(""));
            let st = s.guilds.values().flat_map(|g| g.stickers.iter()).next().map(|st| StickerItem { id: st.id, name: st.name.clone(), format_type: st.format_type }).unwrap_or(StickerItem { id: Id(8_001), name: "Wave".into(), format_type: 1 });
            m.sticker_items = vec![st];
            m
        }
        MsgKind::Emoji => {
            let custom = s.guilds.values().flat_map(|g| g.emojis.iter()).find(|e| e.id.is_some()).cloned();
            let t = match custom {
                Some(e) => format!("<{}:{}:{}> nice", if e.animated { "a" } else { "" }, e.name.unwrap_or_default(), e.id.unwrap_or_default()),
                None => "\u{1F389}".into(),
            };
            srv.compose(s, ch, author, text.as_deref().unwrap_or(&t))
        }
    }
}

/// Post a message of `kind` as `author` in `ch`.
pub fn inject(srv: &mut Server, s: &mut Store, ch: Id, author: Id, kind: MsgKind, text: Option<&str>) -> Vec<Event> {
    let m = make(srv, s, ch, author, kind, text);
    srv.post(s, m)
}

/// A random kind, weighted towards plain text.
pub fn random_kind(srv: &mut Server, mention_pct: u32) -> MsgKind {
    if srv.chance(mention_pct) {
        return MsgKind::Mention;
    }
    match srv.below(20) {
        0 => MsgKind::Image,
        1 => MsgKind::Embed,
        2 => MsgKind::Code,
        3 => MsgKind::Long,
        4 | 5 => MsgKind::Reply,
        6 => MsgKind::Emoji,
        7 if srv.chance(30) => MsgKind::Forward,
        8 if srv.chance(30) => MsgKind::Sticker,
        _ => MsgKind::Text,
    }
}

/// `n` messages from random speakers in `ch` (a burst, as fast as possible).
pub fn burst(srv: &mut Server, s: &mut Store, ch: Id, n: usize) -> Vec<Event> {
    let who = speakers(s, ch);
    if who.is_empty() {
        return vec![];
    }
    let mut ev = vec![];
    for _ in 0..n {
        let a = who[srv.below(who.len())];
        let k = random_kind(srv, 0);
        ev.extend(inject(srv, s, ch, a, k, None));
    }
    ev
}

/// One chatter step: somebody does something somewhere.
pub fn tick(srv: &mut Server, s: &mut Store) -> Vec<Event> {
    let cfg = srv.chatter.clone();
    let focused = srv.focused();
    let chans = postable(s);
    let ch = match focused.filter(|c| chans.contains(c)) {
        Some(f) if cfg.here_only || srv.chance(50) => f,
        _ if cfg.here_only => return vec![],
        _ => match chans.get(srv.below(chans.len())) {
            Some(c) => *c,
            None => return vec![],
        },
    };
    let who = speakers(s, ch);
    if who.is_empty() {
        return vec![];
    }
    let user = who[srv.below(who.len())];
    let roll = srv.below(100);
    match roll {
        0..=54 => {
            let k = random_kind(srv, cfg.mention_pct);
            inject(srv, s, ch, user, k, None)
        }
        55..=69 => srv.typing(s, ch, user),
        70..=79 => {
            let target = srv.latest_where(ch, |m| !m.is_system()).map(|m| m.id);
            let e = ["\u{1F44D}", "\u{1F602}", "\u{1F440}", "\u{1F525}", "\u{1F980}"][srv.below(5)];
            match target {
                Some(id) => srv.react(s, ch, id, user, &Emoji { name: Some(e.into()), ..Default::default() }, true),
                None => vec![],
            }
        }
        80..=85 => {
            let me = s.me.id;
            let target = srv.latest_where(ch, |m| m.author.id != me && !m.is_system() && m.message_snapshots.is_empty() && !m.content.is_empty()).map(|m| (m.id, m.content.clone()));
            match target {
                Some((id, c)) => srv.edit(s, ch, id, &format!("{c} (edited)")),
                None => vec![],
            }
        }
        86..=89 => {
            let me = s.me.id;
            let target = srv.latest_where(ch, |m| m.author.id != me && !m.is_system()).map(|m| m.id);
            match target {
                Some(id) => srv.delete(s, ch, id),
                None => vec![],
            }
        }
        _ => {
            let st = [Status::Online, Status::Idle, Status::Dnd, Status::Online, Status::Offline][srv.below(5)];
            let custom = srv.chance(30).then(|| LINES[srv.below(LINES.len())].to_owned());
            srv.presence(s, user, st, custom)
        }
    }
}
