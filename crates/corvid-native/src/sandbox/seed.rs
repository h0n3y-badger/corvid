//! The sandbox's starting world: the demo store (guilds, channels, users,
//! the hand-built #general tail) plus server-side history the client hasn't
//! loaded yet: 550 older #general messages and #scroll-test, a channel of
//! thousands of messages of every height (images, embeds, code blocks, long
//! text, replies) for testing scrolling and history jumps. Every
//! #scroll-test message starts with its index, `[#1234]`.
// SPDX-License-Identifier: MIT

use super::server::{iso, Server};
use corvid_discord::markdown::Block;
use corvid_discord::model::*;
use corvid_discord::Store;
use std::collections::HashMap;

/// The big-history channel.
pub const CH_SCROLL: Id = Id(10_014);
/// Messages in #scroll-test.
pub const SCROLL_COUNT: usize = 5000;
/// Older #general messages held server-side only.
const GENERAL_OLDER: usize = 550;

/// Seed world: client store (with the demo's loaded windows), the demo's
/// hand-built ASTs, and the server.
pub fn build() -> (Store, HashMap<Id, Vec<Block>>, Server) {
    let (mut store, ast) = crate::demo::build();
    // #scroll-test under "Text Channels".
    let cat = store.channels.get(&crate::demo::CH_GENERAL).and_then(|c| c.parent_id);
    store.channels.insert(
        CH_SCROLL,
        Channel {
            id: CH_SCROLL,
            kind: ChannelKind::Text,
            guild_id: Some(crate::demo::G_MAIN),
            name: Some("scroll-test".into()),
            topic: Some(format!("{SCROLL_COUNT} messages of mixed heights for scroll testing. Each one starts with its index: [#n].")),
            parent_id: cat,
            position: 4,
            ..Default::default()
        },
    );
    store.guild_channels.entry(crate::demo::G_MAIN).or_default().push(CH_SCROLL);

    // Server history: what the demo windows hold (minus client-only local
    // state), plus what was never loaded.
    let mut history: HashMap<Id, Vec<Message>> = HashMap::new();
    for (c, w) in &store.messages {
        let msgs = w.messages.iter().filter(|m| !m.local.pending && !m.local.failed && m.local.deleted_at.is_none()).map(|m| {
            let mut m = m.clone();
            m.local = Default::default();
            m
        });
        history.insert(*c, msgs.collect());
    }
    for c in store.channels.keys() {
        history.entry(*c).or_default();
    }
    // Older #general.
    if let Some(first) = store.messages.get(&crate::demo::CH_GENERAL).and_then(|w| w.messages.front()).cloned() {
        let mut first = first;
        let mut older: Vec<Message> = vec![];
        while older.len() < GENERAL_OLDER {
            let batch = crate::demo::older_batch(&store, crate::demo::CH_GENERAL, &first, 50);
            let Some(last) = batch.last().cloned() else { break };
            older.extend(batch);
            first = last;
        }
        let h = history.entry(crate::demo::CH_GENERAL).or_default();
        older.reverse();
        older.append(h);
        *h = older;
    }
    // #scroll-test.
    let big = big_history(&store, CH_SCROLL, SCROLL_COUNT, crate::fmt::now_ms() - 20 * 60_000);
    if let (Some(c), Some(last)) = (store.channels.get_mut(&CH_SCROLL), big.last()) {
        c.last_message_id = Some(last.id);
    }
    store.read_states.insert(CH_SCROLL, ReadState { last_message_id: big.last().map(|m| m.id), mention_count: 0 });
    history.insert(CH_SCROLL, big);

    let mut srv = Server::new(history);
    // A pinned message or two for the pins panel.
    if let Some(h) = srv.history.get_mut(&CH_SCROLL) {
        for i in [10usize, 2500, 4990] {
            if let Some(m) = h.get_mut(i) {
                m.pinned = true;
            }
        }
    }
    (store, ast, srv)
}

/// A deterministic pseudo-random stream for content generation.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const WORDS: &[&str] = &[
    "the", "list", "scroll", "anchor", "render", "frame", "message", "height", "image", "embed", "layout", "virtual", "window", "jump", "present", "history",
    "load", "older", "newer", "page", "batch", "gpu", "text", "shape", "measure", "cache", "row", "offset", "bottom", "top", "follow", "tail", "pixel",
    "glyph", "wrap", "line", "block", "code", "quote", "reply", "react", "thread", "forum", "voice", "stream", "sticker", "emoji", "spoiler", "link",
];

const CODE: &[&str] = &[
    "fn main() {\n    let v: Vec<u32> = (0..10).collect();\n    println!(\"{v:?}\");\n}",
    "impl ListState {\n    pub fn scroll_to(&mut self, ix: usize) {\n        self.logical_scroll_top = Some(ListOffset { item_ix: ix, offset_in_item: px(0.) });\n    }\n}",
    "SELECT id, content\n  FROM messages\n WHERE channel_id = ?1\n ORDER BY id DESC\n LIMIT 50;",
    "#!/bin/sh\nset -eu\nfor f in *.png; do\n  magick \"$f\" -resize 50% \"small-$f\"\ndone",
    "{\n  \"id\": \"10014\",\n  \"type\": 0,\n  \"name\": \"scroll-test\",\n  \"position\": 4\n}",
];

fn sentence(g: &mut Gen, base: usize, extra: usize) -> String {
    let words = base + if extra > 0 { g.below(extra) } else { 0 };
    let mut s = String::new();
    for i in 0..words {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(WORDS[g.below(WORDS.len())]);
    }
    if let Some(c) = s.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    s.push('.');
    s
}

fn image(ch: Id, id: Id, k: usize, w: u32, h: u32, spoiler: bool) -> Attachment {
    let name = format!("{}shot-{k}.png", if spoiler { "SPOILER_" } else { "" });
    Attachment {
        id: Id(id.0 + 1 + k as u64),
        filename: name.clone(),
        content_type: Some("image/png".into()),
        size: (w * h) as u64 / 3,
        url: format!("https://cdn.discordapp.com/attachments/{ch}/{id}/{name}"),
        proxy_url: format!("https://media.discordapp.net/attachments/{ch}/{id}/{name}"),
        width: Some(w),
        height: Some(h),
        ..Default::default()
    }
}

/// `n` messages ending around `end_ms`, oldest first.
pub fn big_history(s: &Store, ch: Id, n: usize, end_ms: i64) -> Vec<Message> {
    let guild = s.channels.get(&ch).and_then(|c| c.guild_id);
    let mut authors: Vec<Id> = s.users.keys().copied().filter(|u| u.0 >= 100 && u.0 < 120).collect();
    authors.sort();
    let mut g = Gen(0xC0FFEE ^ ch.0);
    // Timestamps: walk backwards from the end, then reverse.
    let mut times = Vec::with_capacity(n);
    let mut t = end_ms;
    for _ in 0..n {
        times.push(t);
        t -= match g.below(40) {
            0 => 5 * 3_600_000 + g.below(8) as i64 * 3_600_000, // a quiet night: date separators
            1..=3 => 15 * 60_000,
            _ => 15_000 + g.below(150) as i64 * 1000,
        };
    }
    times.reverse();
    let mut out: Vec<Message> = Vec::with_capacity(n);
    let mut author = authors[0];
    let mut seq = 0u64;
    for (i, tms) in times.into_iter().enumerate() {
        if g.below(3) == 0 {
            author = authors[g.below(authors.len())];
        }
        seq += 1;
        let id = Id(Id::from_timestamp_ms(tms as u64).0 + (seq % 4096));
        let id = match out.last() {
            Some(l) if l.id >= id => Id(l.id.0 + 1),
            _ => id,
        };
        let mut m = Message {
            id,
            channel_id: ch,
            guild_id: guild,
            author: s.users.get(&author).cloned().unwrap_or_default(),
            timestamp: iso(id.timestamp_ms() as i64),
            ..Default::default()
        };
        let tag = format!("[#{i}]");
        match g.below(20) {
            0 | 1 => {
                // Long text, several paragraphs.
                let paras = 1 + g.below(4);
                let mut body: Vec<String> = vec![];
                for _ in 0..paras {
                    let n = 2 + g.below(5);
                    let mut p = vec![];
                    for _ in 0..n {
                        p.push(sentence(&mut g, 6, 14));
                    }
                    body.push(p.join(" "));
                }
                m.content = format!("{tag} {}", body.join("\n\n"));
            }
            2 => {
                let lang = ["rust", "sql", "sh", "json", ""][g.below(5)];
                m.content = format!("{tag} here's the snippet:\n```{lang}\n{}\n```", CODE[g.below(CODE.len())]);
            }
            3 | 4 => {
                // One image, any shape.
                let (w, h) = [(1600, 400), (400, 1200), (800, 800), (120, 90), (1920, 1080), (640, 2000), (300, 300)][g.below(7)];
                m.content = if g.below(2) == 0 { format!("{tag} look") } else { tag.clone() };
                m.attachments = vec![image(ch, id, 0, w, h, g.below(12) == 0)];
            }
            5 => {
                let k = 2 + g.below(3);
                m.content = format!("{tag} album");
                m.attachments = (0..k).map(|j| image(ch, id, j, 800 + 100 * j as u32, 600, false)).collect();
            }
            6 => {
                // Rich embed with fields and a thumbnail.
                m.content = format!("{tag} build report");
                m.embeds = vec![Embed {
                    kind: Some("rich".into()),
                    title: Some(format!("Build #{i} {}", if g.below(4) == 0 { "failed" } else { "passed" })),
                    description: Some(sentence(&mut g, 18, 0)),
                    color: Some([0xa6e3a1, 0xf38ba8, 0x89b4fa][g.below(3)]),
                    fields: (0..g.below(5)).map(|k| EmbedField { name: format!("Step {k}"), value: sentence(&mut g, 4, 0), inline: k % 2 == 0 }).collect(),
                    thumbnail: Some(EmbedMedia { url: format!("https://example.com/thumb{i}.png"), proxy_url: Some(format!("https://images-ext-1.discordapp.net/external/sandbox/thumb{i}.png")), width: Some(80), height: Some(80) }),
                    footer: Some(EmbedFooter { text: "corvid-ci".into(), ..Default::default() }),
                    ..Default::default()
                }];
            }
            7 => {
                // Link preview with a big image.
                let url = format!("https://example.com/article/{i}");
                m.content = format!("{tag} {url}");
                m.embeds = vec![Embed {
                    kind: Some("article".into()),
                    url: Some(url),
                    title: Some(sentence(&mut g, 7, 0)),
                    description: Some(sentence(&mut g, 25, 0)),
                    provider: Some(EmbedProvider { name: Some("Example News".into()), url: None }),
                    image: Some(EmbedMedia { url: format!("https://example.com/hero{i}.jpg"), proxy_url: Some(format!("https://images-ext-1.discordapp.net/external/sandbox/hero{i}.jpg")), width: Some(1200), height: Some(630) }),
                    ..Default::default()
                }];
            }
            8 if out.len() > 5 => {
                // Reply to something recent.
                let back = 1 + g.below(out.len().min(40));
                let r = out[out.len() - back].clone();
                m.kind = 19;
                m.content = format!("{tag} {}", sentence(&mut g, 3, 8));
                m.message_reference = Some(MessageReference { kind: 0, message_id: Some(r.id), channel_id: Some(ch), guild_id: guild });
                m.referenced_message = Some(Box::new(Message { referenced_message: None, ..r }));
            }
            9 => {
                m.content = format!("{tag} notes:\n> {}\n> {}\n- {}\n- {}\n  - {}", sentence(&mut g, 6, 0), sentence(&mut g, 4, 0), sentence(&mut g, 3, 0), sentence(&mut g, 5, 0), sentence(&mut g, 2, 0));
            }
            10 => {
                m.content = format!("{tag} \u{1F980}\u{1F980}\u{1F980}");
            }
            11 => {
                m.content = format!("{tag} the logs");
                m.attachments = vec![Attachment {
                    id: Id(id.0 + 1),
                    filename: format!("log-{i}.txt"),
                    content_type: Some("text/plain".into()),
                    size: 1024 * (1 + g.below(900) as u64),
                    url: format!("https://cdn.discordapp.com/attachments/{ch}/{id}/log-{i}.txt"),
                    proxy_url: format!("https://media.discordapp.net/attachments/{ch}/{id}/log-{i}.txt"),
                    ..Default::default()
                }];
            }
            _ => {
                m.content = format!("{tag} {}", sentence(&mut g, 1, 12));
            }
        }
        if g.below(9) == 0 {
            let e = ["\u{1F44D}", "\u{1F602}", "\u{1F440}", "\u{2764}\u{FE0F}", "\u{1F980}"][g.below(5)];
            m.reactions.push(Reaction { emoji: Emoji { name: Some(e.into()), ..Default::default() }, count: 1 + g.below(6) as u32, ..Default::default() });
        }
        out.push(m);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_history_is_sorted_and_big() {
        let (s, _, srv) = build();
        assert_eq!(srv.history[&CH_SCROLL].len(), SCROLL_COUNT);
        assert!(srv.history[&crate::demo::CH_GENERAL].len() > s.messages[&crate::demo::CH_GENERAL].messages.len() + 500);
        for h in srv.history.values() {
            assert!(h.windows(2).all(|w| w[0].id < w[1].id), "history ids strictly increasing");
        }
        // Not loaded client-side until selected.
        assert!(!s.messages.contains_key(&CH_SCROLL));
        assert!(srv.history[&CH_SCROLL].iter().enumerate().all(|(i, m)| m.content.starts_with(&format!("[#{i}]"))));
        // Varied heights: images, embeds, code, replies all present.
        let h = &srv.history[&CH_SCROLL];
        assert!(h.iter().any(|m| !m.attachments.is_empty()));
        assert!(h.iter().any(|m| !m.embeds.is_empty()));
        assert!(h.iter().any(|m| m.content.contains("```")));
        assert!(h.iter().any(|m| m.referenced_message.is_some()));
    }
}
