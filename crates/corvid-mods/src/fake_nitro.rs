//! FakeNitro, natively: send custom emojis/stickers you can't use as image
//! links, and show such links (from you or other FakeNitro users) as real
//! emojis/stickers again. Same rules as js/plugins/fakeNitro.js (the
//! clean-room rewrite), minus the web-only cosmetics.
//!
//! Not ported yet: APNG sticker → GIF upload (APNG stickers are sent as a
//! PNG link, which shows the first frame).
// SPDX-License-Identifier: MIT

use corvid_discord::{
    Store,
    markdown::{Block, Inline},
    model::{Emoji, Id, Message, Sticker, StickerItem, perms},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Pixel size of emoji links you send.
    pub emoji_size: u32,
    pub sticker_size: u32,
    /// Send `[name](url)` instead of a bare URL.
    pub masked_links: bool,
    /// Masked link text; `{{NAME}}` = emoji/sticker name.
    pub link_text: String,
    /// Render received fake links as emojis/stickers.
    pub transform_received: bool,
    /// Also transform links inside longer messages (not only link-only ones).
    pub transform_compound: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            emoji_size: 48,
            sticker_size: 160,
            masked_links: true,
            link_text: "{{NAME}}".into(),
            transform_received: true,
            transform_compound: true,
        }
    }
}

const F_GIF: u8 = 4;

static EMOJI_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<(a?):(\w+):(\d+)>").unwrap());
static EMOJI_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://(?:cdn\.discordapp\.com|media\.discordapp\.net)/emojis/(\d+)\.(png|webp|gif|jpe?g|avif)(?:\?([^\s#]*))?").unwrap()
});
static STICKER_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://(?:media\.discordapp\.net|cdn\.discordapp\.com)/stickers/(\d+)\.(png|gif|webp|json)(?:\?([^\s#]*))?").unwrap()
});
static GIF_STICKER_ATTACHMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\d{15,22})\.gif$").unwrap());

fn query_param(q: Option<&str>, key: &str) -> Option<String> {
    url::form_urlencoded::parse(q?.as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// The guild an emoji belongs to, and the emoji.
pub fn find_emoji(store: &Store, id: Id) -> Option<(Id, &Emoji)> {
    store.guilds.values().find_map(|g| g.emojis.iter().find(|e| e.id == Some(id)).map(|e| (g.id, e)))
}

pub fn find_sticker(store: &Store, id: Id) -> Option<&Sticker> {
    store.guilds.values().find_map(|g| g.stickers.iter().find(|s| s.id == id))
}

fn channel_guild(store: &Store, channel: Id) -> Option<Id> {
    store.channels.get(&channel).and_then(|c| c.guild_id)
}

fn can(store: &Store, channel: Id, bit: u64) -> bool {
    channel_guild(store, channel).is_none() || store.permissions(store.me.id, channel) & bit != 0
}

/// Could Discord accept this emoji from us in `channel` without FakeNitro?
pub fn can_really_use_emoji(store: &Store, emoji_guild: Id, emoji: &Emoji, channel: Id) -> bool {
    if emoji.id.is_none() {
        return true;
    }
    if emoji.available == Some(false) {
        return false;
    }
    let guild = channel_guild(store, channel);
    let same_guild = guild == Some(emoji_guild);
    // Role-restricted emoji: only for members with one of the roles.
    if !emoji.roles.is_empty() {
        let has_role = store
            .members
            .get(&emoji_guild)
            .and_then(|m| m.get(&store.me.id))
            .is_some_and(|m| m.roles.iter().any(|r| emoji.roles.contains(r)));
        if !has_role {
            return false;
        }
    }
    let perks = store.me.premium_type.unwrap_or(0) >= 1;
    if perks && (same_guild || can(store, channel, perms::USE_EXTERNAL_EMOJIS)) {
        return true;
    }
    !emoji.animated && same_guild
}

pub fn can_really_use_sticker(store: &Store, sticker: &Sticker, channel: Id) -> bool {
    if sticker.guild_id.is_none() {
        return true; // Discord's own packs
    }
    if sticker.available == Some(false) {
        return false;
    }
    let guild = channel_guild(store, channel);
    if guild.is_some() && sticker.guild_id == guild {
        return true;
    }
    store.me.premium_type.unwrap_or(0) > 1 && can(store, channel, perms::USE_EXTERNAL_STICKERS)
}

fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '[' | ']' | '\\')).collect::<String>().trim().to_owned()
}

fn link_text(url: &str, name: &str, s: &Settings) -> String {
    if !s.masked_links {
        return url.to_owned();
    }
    let mut text: String =
        s.link_text.replace("{{NAME}}", &clean_name(name)).chars().filter(|c| !matches!(c, '[' | ']')).collect();
    text = text.trim().to_owned();
    if text.is_empty() {
        text = clean_name(name);
    }
    if text.is_empty() {
        text = "emoji".into();
    }
    format!("[{text}]({url})")
}

pub fn emoji_url(id: Id, name: &str, animated: bool, s: &Settings) -> String {
    let ext = if animated { "gif" } else { "webp" };
    format!("https://cdn.discordapp.com/emojis/{id}.{ext}?size={}&name={}&lossless=true", s.emoji_size, enc(name))
}

pub fn sticker_url(sticker: &Sticker, s: &Settings) -> String {
    let ext = if sticker.format_type == F_GIF { "gif" } else { "png" };
    format!(
        "https://media.discordapp.net/stickers/{}.{ext}?size={}&name={}&lossless=true",
        sticker.id,
        s.sticker_size,
        enc(&sticker.name)
    )
}

/// The text to send instead of an unusable sticker.
pub fn sticker_link(sticker: &Sticker, s: &Settings) -> String {
    link_text(&sticker_url(sticker, s), &sticker.name, s)
}

/// Insert `repl` for `[start, end)`, padding with spaces where it would touch text.
fn splice_spaced(s: &str, start: usize, end: usize, repl: &str) -> String {
    let (before, after) = (&s[..start], &s[end..]);
    let pad_l = if !before.is_empty() && !before.ends_with(char::is_whitespace) { " " } else { "" };
    let pad_r = if !after.is_empty() && !after.starts_with(char::is_whitespace) { " " } else { "" };
    format!("{before}{pad_l}{repl}{pad_r}{after}")
}

/// Send path: rewrite `<:name:id>` / `<a:name:id>` we can't really use in
/// `channel` into emoji links. Returns (content, rewritten count).
pub fn rewrite_outgoing(content: &str, store: &Store, channel: Id, s: &Settings) -> (String, usize) {
    if !s.enabled {
        return (content.to_owned(), 0);
    }
    let mut parts = Vec::new();
    for m in EMOJI_TOKEN.captures_iter(content) {
        let all = m.get(0).unwrap();
        if all.start() > 0 && content.as_bytes()[all.start() - 1] == b'\\' {
            continue;
        }
        if in_code(content, all.start()) {
            continue;
        }
        let Ok(id) = m[3].parse::<u64>().map(Id) else { continue };
        let Some((guild, emoji)) = find_emoji(store, id) else { continue };
        if can_really_use_emoji(store, guild, emoji, channel) {
            continue;
        }
        let name = emoji.name.clone().unwrap_or_else(|| m[2].to_owned());
        let animated = emoji.animated || &m[1] == "a";
        parts.push((all.start(), all.end(), link_text(&emoji_url(id, &name, animated, s), &name, s)));
    }
    let n = parts.len();
    let mut out = content.to_owned();
    for (a, b, r) in parts.into_iter().rev() {
        out = splice_spaced(&out, a, b, &r);
    }
    (out, n)
}

/// Is byte offset `at` inside an inline code span or a fenced block?
fn in_code(s: &str, at: usize) -> bool {
    let before = &s[..at];
    let fences = before.matches("```").count();
    if fences % 2 == 1 {
        return true;
    }
    let tail = before.rsplit("```").next().unwrap_or(before);
    let line = tail.rsplit('\n').next().unwrap_or(tail);
    line.matches('`').count() % 2 == 1
}

// ------------------------------------------------------------ receiving

#[derive(Debug, Clone, PartialEq)]
pub enum FakeLink {
    Emoji { id: Id, name: String, animated: bool },
    Sticker(StickerItem),
}

/// Parse a fake emoji / sticker link.
pub fn parse_link(url: &str, store: Option<&Store>) -> Option<FakeLink> {
    if let Some(m) = EMOJI_URL.captures(url) {
        let id = Id(m[1].parse().ok()?);
        let q = m.get(3).map(|q| q.as_str());
        let known = store.and_then(|s| find_emoji(s, id)).and_then(|(_, e)| e.name.clone());
        let name = known.or_else(|| query_param(q, "name")).unwrap_or_else(|| "FakeNitroEmoji".into());
        let animated = m[2].eq_ignore_ascii_case("gif") || query_param(q, "animated").as_deref() == Some("true");
        return Some(FakeLink::Emoji { id, name, animated });
    }
    if let Some(m) = STICKER_URL.captures(url) {
        if m[2].eq_ignore_ascii_case("json") {
            return None;
        }
        let id = Id(m[1].parse().ok()?);
        let q = m.get(3).map(|q| q.as_str());
        let known = store.and_then(|s| find_sticker(s, id));
        let format_type = known.map(|k| k.format_type).unwrap_or(if m[2].eq_ignore_ascii_case("gif") { F_GIF } else { 1 });
        let name = known.map(|k| k.name.clone()).or_else(|| query_param(q, "name")).unwrap_or_else(|| "FakeNitro Sticker".into());
        return Some(FakeLink::Sticker(StickerItem { id, name, format_type }));
    }
    None
}

/// Render-side result for one message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Received {
    /// The AST with fake emoji links turned into CustomEmoji and fake
    /// sticker links removed.
    pub blocks: Vec<Block>,
    /// Stickers to show under the message.
    pub stickers: Vec<StickerItem>,
    /// Embed URLs to hide (the link previews of the fake links).
    pub hide_embed_urls: Vec<String>,
    /// Attachment ids to hide (GIF stickers uploaded as "<id>.gif").
    pub hide_attachments: Vec<Id>,
}

fn only_link(content: &str) -> bool {
    let c = content.trim();
    !c.is_empty() && (!c.contains(char::is_whitespace) || (c.starts_with('[') && c.ends_with(')') && !c.contains('\n')))
}

/// Transform a parsed message for display. Returns None when nothing changes
/// (render `blocks` as they are).
pub fn transform_received(msg: &Message, blocks: &[Block], store: &Store, s: &Settings) -> Option<Received> {
    if !s.enabled || !s.transform_received {
        return None;
    }
    let mut r = Received::default();
    let text_ok = s.transform_compound || only_link(&msg.content);
    if text_ok && msg.content.contains("discordapp.") {
        r.blocks = blocks.iter().map(|b| map_block(b, store, &mut r.stickers, &mut r.hide_embed_urls)).collect();
    }
    if (s.transform_compound || msg.content.trim().is_empty()) && !msg.attachments.is_empty() {
        for a in &msg.attachments {
            if let Some(m) = GIF_STICKER_ATTACHMENT.captures(&a.filename)
                && let Some(st) = m[1].parse().ok().and_then(|id| find_sticker(store, Id(id)))
            {
                if !r.stickers.iter().any(|x| x.id == st.id) {
                    r.stickers.push(StickerItem { id: st.id, name: st.name.clone(), format_type: st.format_type });
                }
                r.hide_attachments.push(a.id);
            }
        }
    }
    if r.stickers.is_empty() && r.hide_embed_urls.is_empty() && r.hide_attachments.is_empty() {
        return None;
    }
    if r.blocks.is_empty() {
        r.blocks = blocks.to_vec();
    }
    Some(r)
}

fn map_block(b: &Block, store: &Store, st: &mut Vec<StickerItem>, hide: &mut Vec<String>) -> Block {
    let mi = |v: &[Inline], st: &mut Vec<StickerItem>, hide: &mut Vec<String>| map_inlines(v, store, st, hide);
    match b {
        Block::Paragraph(v) => Block::Paragraph(mi(v, st, hide)),
        Block::Heading(n, v) => Block::Heading(*n, mi(v, st, hide)),
        Block::Subtext(v) => Block::Subtext(mi(v, st, hide)),
        Block::Quote(bs) => Block::Quote(bs.iter().map(|b| map_block(b, store, st, hide)).collect()),
        Block::List { ordered, start, items } => Block::List {
            ordered: *ordered,
            start: *start,
            items: items.iter().map(|it| it.iter().map(|b| map_block(b, store, st, hide)).collect()).collect(),
        },
        Block::CodeBlock { .. } => b.clone(),
    }
}

fn map_inlines(v: &[Inline], store: &Store, st: &mut Vec<StickerItem>, hide: &mut Vec<String>) -> Vec<Inline> {
    let mut out = Vec::with_capacity(v.len());
    for i in v {
        let rec = |v: &Vec<Inline>, st: &mut Vec<StickerItem>, hide: &mut Vec<String>| map_inlines(v, store, st, hide);
        match i {
            Inline::Link { url, .. } => match parse_link(url, Some(store)) {
                Some(FakeLink::Emoji { id, name, animated }) => {
                    hide.push(url.clone());
                    out.push(Inline::CustomEmoji { id, name, animated });
                }
                Some(FakeLink::Sticker(item)) => {
                    hide.push(url.clone());
                    if !st.iter().any(|x| x.id == item.id) {
                        st.push(item);
                    }
                }
                None => out.push(i.clone()),
            },
            Inline::Bold(c) => out.push(Inline::Bold(rec(c, st, hide))),
            Inline::Italic(c) => out.push(Inline::Italic(rec(c, st, hide))),
            Inline::Underline(c) => out.push(Inline::Underline(rec(c, st, hide))),
            Inline::Strike(c) => out.push(Inline::Strike(rec(c, st, hide))),
            Inline::Spoiler(c) => out.push(Inline::Spoiler(rec(c, st, hide))),
            other => out.push(other.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_discord::model::{Channel, ChannelKind, Guild, User};

    fn store(premium: u8) -> Store {
        let mut s = Store { me: User { id: Id(1), premium_type: Some(premium), ..Default::default() }, ..Default::default() };
        for (gid, eid, animated) in [(100, 1000, false), (200, 2000, false), (200, 2001, true)] {
            let g = s.guilds.entry(Id(gid)).or_insert_with(|| Guild { id: Id(gid), ..Default::default() });
            g.emojis.push(Emoji { id: Some(Id(eid)), name: Some(format!("e{eid}")), animated, ..Default::default() });
        }
        s.guilds.get_mut(&Id(200)).unwrap().stickers.push(Sticker {
            id: Id(5000),
            name: "wave".into(),
            format_type: 1,
            guild_id: Some(Id(200)),
            ..Default::default()
        });
        s.channels.insert(Id(10), Channel { id: Id(10), guild_id: Some(Id(100)), ..Default::default() });
        s.channels.insert(Id(20), Channel { id: Id(20), kind: ChannelKind::Dm, ..Default::default() });
        s
    }

    #[test]
    fn rewrites_only_unusable_emojis() {
        let s = store(0);
        let set = Settings::default();
        let (out, n) = rewrite_outgoing("hi <:e1000:1000> and<:e2000:2000>!", &s, Id(10), &set);
        assert_eq!(n, 1);
        assert_eq!(
            out,
            "hi <:e1000:1000> and [e2000](https://cdn.discordapp.com/emojis/2000.webp?size=48&name=e2000&lossless=true) !"
        );
        // Animated emoji from the same guild needs nitro too.
        let (out, n) = rewrite_outgoing("<a:e2001:2001>", &s, Id(20), &set);
        assert_eq!(n, 1);
        assert!(out.contains("2001.gif"), "{out}");
    }

    #[test]
    fn leaves_code_escapes_and_nitro_users_alone() {
        let s = store(0);
        let set = Settings::default();
        assert_eq!(rewrite_outgoing("`<:e2000:2000>`", &s, Id(10), &set).1, 0);
        assert_eq!(rewrite_outgoing("```\n<:e2000:2000>\n```", &s, Id(10), &set).1, 0);
        assert_eq!(rewrite_outgoing("\\<:e2000:2000>", &s, Id(10), &set).1, 0);
        let nitro = store(2);
        assert_eq!(rewrite_outgoing("<:e2000:2000> <a:e2001:2001>", &nitro, Id(20), &set).1, 0);
    }

    #[test]
    fn bare_links_when_unmasked() {
        let s = store(0);
        let set = Settings { masked_links: false, emoji_size: 64, ..Default::default() };
        let (out, _) = rewrite_outgoing("<:e2000:2000>", &s, Id(10), &set);
        assert_eq!(out, "https://cdn.discordapp.com/emojis/2000.webp?size=64&name=e2000&lossless=true");
    }

    #[test]
    fn stickers() {
        let s = store(0);
        let st = find_sticker(&s, Id(5000)).unwrap();
        assert!(!can_really_use_sticker(&s, st, Id(10)));
        assert_eq!(
            sticker_link(st, &Settings::default()),
            "[wave](https://media.discordapp.net/stickers/5000.png?size=160&name=wave&lossless=true)"
        );
    }

    #[test]
    fn received_links_become_emojis_and_stickers() {
        let s = store(0);
        let url = "https://cdn.discordapp.com/emojis/2001.gif?size=48&name=e2001&lossless=true".to_owned();
        let surl = "https://media.discordapp.net/stickers/5000.png?size=160&name=wave".to_owned();
        let msg = Message { content: format!("look [e2001]({url}) [wave]({surl})"), ..Default::default() };
        let blocks = vec![Block::Paragraph(vec![
            Inline::Text("look ".into()),
            Inline::Link { url: url.clone(), label: Some(vec![Inline::Text("e2001".into())]), suppress_embed: false },
            Inline::Text(" ".into()),
            Inline::Link { url: surl.clone(), label: None, suppress_embed: false },
        ])];
        let r = transform_received(&msg, &blocks, &s, &Settings::default()).unwrap();
        assert_eq!(
            r.blocks[0],
            Block::Paragraph(vec![
                Inline::Text("look ".into()),
                Inline::CustomEmoji { id: Id(2001), name: "e2001".into(), animated: true },
                Inline::Text(" ".into()),
            ])
        );
        assert_eq!(r.stickers, vec![StickerItem { id: Id(5000), name: "wave".into(), format_type: 1 }]);
        assert_eq!(r.hide_embed_urls, vec![url, surl]);
        // Plain messages: nothing to do.
        let plain = Message { content: "hello".into(), ..Default::default() };
        assert!(transform_received(&plain, &[], &s, &Settings::default()).is_none());
    }

    #[test]
    fn parse_link_unknown_emoji_uses_query_name() {
        assert_eq!(
            parse_link("https://media.discordapp.net/emojis/77.png?name=blob%20cat", None),
            Some(FakeLink::Emoji { id: Id(77), name: "blob cat".into(), animated: false })
        );
        assert_eq!(parse_link("https://cdn.discordapp.com/stickers/9.json", None), None);
        assert_eq!(parse_link("https://evil.example/emojis/1.png", None), None);
    }
}
