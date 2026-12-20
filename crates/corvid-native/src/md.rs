//! Markdown AST → GPUI elements, plus the parse cache (an AST per
//! (message id, content/edit version), so nothing is re-parsed per frame).
// SPDX-License-Identifier: MIT

use crate::images::Images;
use crate::theme::Pal;
use corvid_discord::markdown::{self, Block, Inline};
use corvid_discord::model::{Id, Message, StickerItem};
use corvid_discord::Store;
use corvid_mods::fake_nitro;
use gpui::{
    div, img, prelude::*, px, AnyElement, App, ElementId, FontStyle, FontWeight, HighlightStyle, Hsla, ObjectFit,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, Window,
};
use crate::ui::selection::{SelAtom, SelCtx, SelText};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

/// A parsed body.
#[derive(Default)]
pub struct Parsed {
    pub blocks: Vec<Block>,
    pub jumbo: bool,
    /// FakeNitro: stickers to show (from fake sticker links / GIF uploads).
    pub stickers: Vec<StickerItem>,
    /// FakeNitro: link previews of fake emoji/sticker links to hide.
    pub hide_embed_urls: Vec<String>,
    /// FakeNitro: GIF-sticker attachments shown as stickers instead.
    pub hide_attachments: Vec<Id>,
}

/// What a click inside rendered markdown asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum MdAction {
    /// `masked`: the label differs from the URL (Discord asks before opening).
    OpenUrl { url: String, masked: bool },
    RevealSpoiler(usize),
    User(Id),
    Channel(Id),
    Copy(String),
}

pub type ActionFn = Rc<dyn Fn(MdAction, &mut Window, &mut App)>;

fn hash_of(s: &str, extra: Option<&str>) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    extra.hash(&mut h);
    h.finish()
}

/// Parse cache: message bodies by (id, version) and other strings (embed
/// descriptions, field values, topics) by content hash. Bounded.
#[derive(Default)]
pub struct MdCache {
    messages: RefCell<HashMap<Id, (u64, Rc<Parsed>)>>,
    strings: RefCell<HashMap<u64, Rc<Parsed>>>,
}

const MAX_MESSAGES: usize = 6000;
const MAX_STRINGS: usize = 4000;

impl MdCache {
    /// `overrides`: demo ASTs.
    #[allow(dead_code)]
    pub fn message(&self, id: Id, content: &str, edited: Option<&str>, overrides: Option<&Vec<Block>>) -> Rc<Parsed> {
        self.message_with(id, content, edited, overrides, 0, |b| (b, None))
    }

    /// A message's rendered AST with FakeNitro's receive transform applied
    /// (fake emoji links → emojis, fake sticker links → stickers, their
    /// previews hidden). Cached per (id, content, edit, settings).
    pub fn message_nitro(&self, m: &Message, store: &Store, nitro: &fake_nitro::Settings, overrides: Option<&Vec<Block>>) -> Rc<Parsed> {
        let salt = {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (nitro.enabled, nitro.transform_received, nitro.transform_compound).hash(&mut h);
            m.attachments.len().hash(&mut h);
            h.finish()
        };
        self.message_with(m.id, &m.content, m.edited_timestamp.as_deref(), overrides, salt, |blocks| {
            match fake_nitro::transform_received(m, &blocks, store, nitro) {
                Some(r) => (r.blocks, Some((r.stickers, r.hide_embed_urls, r.hide_attachments))),
                None => (blocks, None),
            }
        })
    }

    #[allow(clippy::type_complexity)]
    fn message_with(
        &self,
        id: Id,
        content: &str,
        edited: Option<&str>,
        overrides: Option<&Vec<Block>>,
        salt: u64,
        transform: impl FnOnce(Vec<Block>) -> (Vec<Block>, Option<(Vec<StickerItem>, Vec<String>, Vec<Id>)>),
    ) -> Rc<Parsed> {
        let v = hash_of(content, edited) ^ salt.rotate_left(17);
        if let Some((ver, p)) = self.messages.borrow().get(&id)
            && *ver == v
        {
            return p.clone();
        }
        let blocks = match overrides {
            Some(b) => b.clone(),
            None if content.is_empty() => vec![],
            None => markdown::parse(content),
        };
        let (blocks, extra) = transform(blocks);
        let jumbo = is_jumbo(&blocks);
        let (stickers, hide_embed_urls, hide_attachments) = extra.unwrap_or_default();
        let p = Rc::new(Parsed { blocks, jumbo, stickers, hide_embed_urls, hide_attachments });
        let mut m = self.messages.borrow_mut();
        if m.len() > MAX_MESSAGES {
            m.clear();
        }
        m.insert(id, (v, p.clone()));
        p
    }

    pub fn text(&self, s: &str) -> Rc<Parsed> {
        let k = hash_of(s, None);
        if let Some(p) = self.strings.borrow().get(&k) {
            return p.clone();
        }
        let blocks = markdown::parse(s);
        let p = Rc::new(Parsed { blocks, ..Default::default() });
        let mut m = self.strings.borrow_mut();
        if m.len() > MAX_STRINGS {
            m.clear();
        }
        m.insert(k, p.clone());
        p
    }

    pub fn len(&self) -> usize {
        self.messages.borrow().len()
    }
}

/// Upstream `is_jumbo` is a fallback for now; this local check does the
/// same thing: only emoji (custom or unicode) and whitespace, 1..=30.
pub fn is_jumbo(blocks: &[Block]) -> bool {
    if markdown::is_jumbo(blocks) {
        return true;
    }
    let [Block::Paragraph(inl)] = blocks else { return false };
    let mut n = 0;
    for i in inl {
        match i {
            Inline::CustomEmoji { .. } | Inline::Emoji(_) => n += 1,
            Inline::Text(t) if t.trim().is_empty() => {}
            Inline::Text(t) if t.chars().all(|c| c.is_whitespace() || is_emoji_char(c)) => n += t.chars().filter(|c| is_emoji_char(*c)).count(),
            _ => return false,
        }
    }
    (1..=30).contains(&n)
}

fn is_emoji_char(c: char) -> bool {
    matches!(c as u32, 0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0x1F000..=0x1F2FF | 0x200D | 0xFE0F)
}

/// Everything rendering needs, borrowed for one message.
pub struct MdCtx<'a> {
    pub store: &'a Store,
    pub guild: Option<Id>,
    pub pal: Pal,
    pub images: &'a Images,
    pub h24: bool,
    pub font_size: f32,
    pub mono: SharedString,
    pub revealed: &'a HashSet<usize>,
    pub on_action: ActionFn,
    pub counter: Cell<usize>,
    pub spoiler_counter: Cell<usize>,
    /// Text of the whole body is muted (edit history, deleted).
    pub color: Option<Hsla>,
    pub scale: f32,
    /// Animated emoji play (autoplay on and window focused, or hovered).
    pub animate: bool,
    /// Text selection (message list); `None` elsewhere.
    pub sel: Option<SelCtx>,
}

impl MdCtx<'_> {
    fn next_id(&self) -> usize {
        let n = self.counter.get();
        self.counter.set(n + 1);
        n
    }
}

/// A styled run of text built from inline nodes.
#[derive(Default)]
struct Run {
    text: String,
    hl: Vec<(Range<usize>, HighlightStyle)>,
    mono: Vec<Range<usize>>,
    clicks: Vec<(Range<usize>, MdAction)>,
}

enum Seg {
    Text(Run),
    Emoji { url: String, name: String },
}

#[derive(Clone, Copy, Default)]
struct St {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    /// Inside a hidden spoiler: (index).
    spoiler: Option<(usize, bool)>,
}

fn style_of(st: St, p: &Pal) -> HighlightStyle {
    let mut h = HighlightStyle::default();
    if st.bold {
        h.font_weight = Some(FontWeight::BOLD);
    }
    if st.italic {
        h.font_style = Some(FontStyle::Italic);
    }
    if st.underline {
        h.underline = Some(UnderlineStyle { thickness: px(1.), color: None, wavy: false });
    }
    if st.strike {
        h.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None });
    }
    if let Some((_, revealed)) = st.spoiler {
        if revealed {
            h.background_color = Some(p.spoiler.opacity(0.35));
        } else {
            h.background_color = Some(p.spoiler);
            h.color = Some(p.spoiler);
        }
    }
    h
}

fn merge(a: HighlightStyle, b: HighlightStyle) -> HighlightStyle {
    HighlightStyle {
        color: b.color.or(a.color),
        font_weight: b.font_weight.or(a.font_weight),
        font_style: b.font_style.or(a.font_style),
        background_color: b.background_color.or(a.background_color),
        underline: b.underline.or(a.underline),
        strikethrough: b.strikethrough.or(a.strikethrough),
        fade_out: b.fade_out.or(a.fade_out),
    }
}

struct Flat<'c, 'a> {
    cx: &'c MdCtx<'a>,
    segs: Vec<Seg>,
    cur: Run,
}

impl Flat<'_, '_> {
    fn push_text(&mut self, s: &str, st: St, extra: Option<HighlightStyle>, click: Option<MdAction>, mono: bool) {
        if s.is_empty() {
            return;
        }
        let start = self.cur.text.len();
        self.cur.text.push_str(s);
        let r = start..self.cur.text.len();
        let mut h = style_of(st, &self.cx.pal);
        if let Some(e) = extra {
            // A hidden spoiler hides pills too.
            h = if matches!(st.spoiler, Some((_, false))) { merge(e, h) } else { merge(h, e) };
        }
        if h != HighlightStyle::default() {
            self.cur.hl.push((r.clone(), h));
        }
        if mono {
            self.cur.mono.push(r.clone());
        }
        // Hidden spoilers swallow clicks: the click reveals.
        match st.spoiler {
            Some((i, false)) => self.cur.clicks.push((r, MdAction::RevealSpoiler(i))),
            _ => {
                if let Some(c) = click {
                    self.cur.clicks.push((r, c));
                }
            }
        }
    }

    fn pill(&mut self, s: &str, st: St, fg: Hsla, bg: Hsla, click: Option<MdAction>) {
        let h = HighlightStyle { color: Some(fg), background_color: Some(bg), font_weight: Some(FontWeight::MEDIUM), ..Default::default() };
        self.push_text(s, st, Some(h), click, false);
    }

    fn walk(&mut self, inl: &[Inline], st: St) {
        let p = self.cx.pal;
        for i in inl {
            match i {
                Inline::Text(t) => self.push_text(t, st, None, None, false),
                Inline::Bold(v) => self.walk(v, St { bold: true, ..st }),
                Inline::Italic(v) => self.walk(v, St { italic: true, ..st }),
                Inline::Underline(v) => self.walk(v, St { underline: true, ..st }),
                Inline::Strike(v) => self.walk(v, St { strike: true, ..st }),
                Inline::Spoiler(v) => {
                    let idx = self.cx.spoiler_counter.get();
                    self.cx.spoiler_counter.set(idx + 1);
                    let revealed = self.cx.revealed.contains(&idx);
                    self.walk(v, St { spoiler: Some((idx, revealed)), ..st });
                }
                Inline::Code(c) => {
                    let h = HighlightStyle { background_color: Some(p.code_bg), ..Default::default() };
                    // Thin spaces pad the code background like Discord's.
                    self.push_text(&format!("\u{2009}{c}\u{2009}"), st, Some(h), None, true);
                }
                Inline::LineBreak => self.push_text("\n", st, None, None, false),
                Inline::Link { url, label, .. } => {
                    let h = HighlightStyle { color: Some(p.link), ..Default::default() };
                    match label {
                        Some(l) => {
                            let start = self.cur.text.len();
                            let hl_start = self.cur.hl.len();
                            self.walk(l, st);
                            let end = self.cur.text.len();
                            let label_text = self.cur.text[start..end].to_owned();
                            for (_, s) in self.cur.hl[hl_start..].iter_mut() {
                                *s = merge(*s, h);
                            }
                            self.cur.hl.push((start..end, merge(style_of(st, &p), h)));
                            if !matches!(st.spoiler, Some((_, false))) {
                                let masked = label_text.trim() != url.as_str();
                                self.cur.clicks.push((start..end, MdAction::OpenUrl { url: url.clone(), masked }));
                            }
                        }
                        None => self.push_text(url, st, Some(h), Some(MdAction::OpenUrl { url: url.clone(), masked: false }), false),
                    }
                }
                Inline::UserMention(u) => {
                    let name = self.cx.store.display_name(self.cx.guild, *u);
                    self.pill(&format!("@{name}"), st, p.mention_fg, p.mention_bg, Some(MdAction::User(*u)));
                }
                Inline::RoleMention(r) => {
                    let role = self.cx.guild.and_then(|g| self.cx.store.guilds.get(&g)).and_then(|g| g.roles.iter().find(|x| x.id == *r));
                    let (name, color) = match role {
                        Some(r) => (r.name.clone(), (r.color != 0).then(|| crate::theme::rgb_u32(r.color))),
                        None => ("unknown-role".into(), None),
                    };
                    let fg = color.unwrap_or(p.mention_fg);
                    self.pill(&format!("@{name}"), st, fg, fg.opacity(0.15), None);
                }
                Inline::ChannelMention(c) => {
                    let name = self.cx.store.channels.get(c).map(|_| self.cx.store.channel_name(*c)).unwrap_or_else(|| "unknown".into());
                    self.pill(&format!("#{name}"), st, p.mention_fg, p.mention_bg, Some(MdAction::Channel(*c)));
                }
                Inline::Everyone => self.pill("@everyone", st, p.mention_fg, p.mention_bg, None),
                Inline::Here => self.pill("@here", st, p.mention_fg, p.mention_bg, None),
                Inline::CustomEmoji { id, name, animated } => {
                    if !self.cur.text.is_empty() {
                        let run = std::mem::take(&mut self.cur);
                        self.segs.push(Seg::Text(run));
                    }
                    let size = if self.cx.scale > 1.5 { 96 } else { 48 };
                    let ext = if *animated { "gif" } else { "webp" };
                    self.segs.push(Seg::Emoji { url: format!("https://cdn.discordapp.com/emojis/{id}.{ext}?size={size}&quality=lossless"), name: name.clone() });
                }
                Inline::Emoji(e) => self.push_text(e, st, None, None, false),
                Inline::Timestamp { unix, style } => {
                    let s = crate::fmt::timestamp_style(*unix, *style, self.cx.h24);
                    let h = HighlightStyle { background_color: Some(p.input), ..Default::default() };
                    self.push_text(&s, st, Some(h), None, false);
                }
                Inline::SlashCommand { name, .. } => self.pill(&format!("/{name}"), st, p.mention_fg, p.mention_bg, None),
            }
        }
    }
}

fn flatten(inl: &[Inline], cx: &MdCtx) -> Vec<Seg> {
    let mut f = Flat { cx, segs: vec![], cur: Run::default() };
    f.walk(inl, St::default());
    if !f.cur.text.is_empty() {
        f.segs.push(Seg::Text(f.cur));
    }
    f.segs
}

fn run_element(run: Run, cx: &MdCtx) -> AnyElement {
    let Run { text, hl, mono, clicks } = run;
    let text = SharedString::from(text);
    let mut st = StyledText::new(text.clone()).with_highlights(hl);
    if !mono.is_empty() {
        let fam = cx.mono.clone();
        st = st.with_font_family_overrides(mono.into_iter().map(|r| (r, fam.clone())));
    }
    let seg = cx.sel.as_ref().map(|s| s.seg(text, false));
    if clicks.is_empty() {
        return match seg {
            Some(seg) => SelText::new(None, st, Some(seg)).into_any_element(),
            None => st.into_any_element(),
        };
    }
    let (ranges, actions): (Vec<_>, Vec<_>) = clicks.into_iter().unzip();
    let on = cx.on_action.clone();
    SelText::new(Some(ElementId::from(("md", cx.next_id()))), st, seg)
        .on_click(ranges, move |i, window, app| {
            if let Some(a) = actions.get(i) {
                on(a.clone(), window, app);
            }
        })
        .into_any_element()
}

/// Split a run at spaces into word runs (for inline-emoji flow layout).
fn split_words(run: Run) -> Vec<Run> {
    let mut out = vec![];
    let mut start = 0;
    let bytes = run.text.as_bytes();
    let mut i = 0;
    while i <= bytes.len() {
        let at_end = i == bytes.len();
        if at_end || bytes[i] == b' ' || bytes[i] == b'\n' {
            let end = if at_end { i } else { i + 1 };
            if end > start {
                let r = start..end;
                let sub = |v: &Vec<(Range<usize>, HighlightStyle)>| -> Vec<(Range<usize>, HighlightStyle)> {
                    v.iter()
                        .filter_map(|(x, h)| {
                            let s = x.start.max(r.start);
                            let e = x.end.min(r.end);
                            (s < e).then(|| (s - r.start..e - r.start, *h))
                        })
                        .collect()
                };
                let mono = run
                    .mono
                    .iter()
                    .filter_map(|x| {
                        let s = x.start.max(r.start);
                        let e = x.end.min(r.end);
                        (s < e).then(|| s - r.start..e - r.start)
                    })
                    .collect();
                let clicks = run
                    .clicks
                    .iter()
                    .filter_map(|(x, a)| {
                        let s = x.start.max(r.start);
                        let e = x.end.min(r.end);
                        (s < e).then(|| (s - r.start..e - r.start, a.clone()))
                    })
                    .collect();
                out.push(Run { text: run.text[r.clone()].to_owned(), hl: sub(&run.hl), mono, clicks });
            }
            start = end;
        }
        i += 1;
    }
    out
}

fn emoji_img(url: &str, name: &str, size: f32, cx: &MdCtx) -> AnyElement {
    let el = match cx.images.get(url) {
        Some(l) => img(cx.images.frame(&l, cx.animate)).size(px(size)).flex_none().object_fit(ObjectFit::Contain).into_any_element(),
        None => div().size(px(size)).flex_none().rounded_sm().bg(cx.pal.input).into_any_element(),
    };
    // Selected whole; copies as `:name:`.
    match &cx.sel {
        Some(s) => SelAtom::new(el, s.seg(format!(":{name}:").into(), true)).into_any_element(),
        None => el,
    }
}

fn paragraph(inl: &[Inline], cx: &MdCtx, jumbo: bool) -> AnyElement {
    let segs = flatten(inl, cx);
    let has_emoji = segs.iter().any(|s| matches!(s, Seg::Emoji { .. }));
    let line = cx.font_size * 1.375;
    if jumbo {
        let size = 48. * cx.scale.min(1.5);
        let mut row = div().flex().flex_row().flex_wrap().items_end().gap_1().text_size(px(size * 0.9)).line_height(px(size * 1.1));
        for s in segs {
            row = row.child(match s {
                Seg::Emoji { url, name } => emoji_img(&url, &name, size, cx),
                Seg::Text(r) => run_element(r, cx),
            });
        }
        return row.into_any_element();
    }
    if !has_emoji {
        let mut segs = segs;
        return match segs.pop() {
            Some(Seg::Text(r)) => div().w_full().child(run_element(r, cx)).into_any_element(),
            _ => div().into_any_element(),
        };
    }
    // Inline emoji: flow words and images in a wrapping row.
    let em = (cx.font_size * 1.375).round();
    let mut row = div().flex().flex_row().flex_wrap().items_center().w_full().line_height(px(line));
    for s in segs {
        match s {
            Seg::Emoji { url, name } => row = row.child(div().px(px(1.)).child(emoji_img(&url, &name, em, cx))),
            Seg::Text(r) => {
                for w in split_words(r) {
                    let nl = w.text.ends_with('\n');
                    row = row.child(run_element(w, cx));
                    if nl {
                        row = row.child(div().w_full().h_0());
                    }
                }
            }
        }
    }
    row.into_any_element()
}

/// Render blocks into a column.
pub fn render(blocks: &[Block], cx: &MdCtx, jumbo: bool) -> AnyElement {
    let mut col = div().flex().flex_col().w_full().min_w_0().gap(px(2.));
    if let Some(c) = cx.color {
        col = col.text_color(c);
    }
    for b in blocks {
        if let Some(s) = &cx.sel {
            s.block();
        }
        col = col.child(block(b, cx, jumbo));
    }
    col.into_any_element()
}

fn block(b: &Block, cx: &MdCtx, jumbo: bool) -> AnyElement {
    let p = cx.pal;
    match b {
        Block::Paragraph(inl) => paragraph(inl, cx, jumbo),
        Block::Heading(level, inl) => {
            let size = match level {
                1 => cx.font_size * 1.6,
                2 => cx.font_size * 1.33,
                _ => cx.font_size * 1.12,
            };
            div()
                .mt(px(if *level == 1 { 8. } else { 4. }))
                .text_size(px(size))
                .line_height(px(size * 1.3))
                .font_weight(FontWeight::BOLD)
                .text_color(p.header)
                .child(paragraph(inl, cx, false))
                .into_any_element()
        }
        Block::Subtext(inl) => div()
            .text_size(px(cx.font_size * 0.8))
            .line_height(px(cx.font_size * 1.1))
            .text_color(p.text_faint)
            .child(paragraph(inl, cx, false))
            .into_any_element(),
        Block::Quote(blocks) => div()
            .flex()
            .flex_row()
            .w_full()
            .child(div().w(px(4.)).flex_none().rounded(px(4.)).bg(p.text_faint.opacity(0.5)))
            .child(div().flex_1().min_w_0().pl(px(12.)).child(render(blocks, cx, false)))
            .into_any_element(),
        Block::CodeBlock { lang, code } => code_block(lang.as_deref(), code, cx),
        Block::List { ordered, start, items } => {
            let mut col = div().flex().flex_col().w_full().pl(px(4.));
            for (i, item) in items.iter().enumerate() {
                let marker = if *ordered { format!("{}.", *start as usize + i) } else { "•".into() };
                col = col.child(
                    div()
                        .flex()
                        .flex_row()
                        .w_full()
                        .child(div().w(px(22.)).flex_none().text_color(p.text_muted).child(marker))
                        .child(div().flex_1().min_w_0().child(render(item, cx, false))),
                );
            }
            col.into_any_element()
        }
    }
}

fn code_block(lang: Option<&str>, code: &str, cx: &MdCtx) -> AnyElement {
    let p = cx.pal;
    let id = cx.next_id();
    let on = cx.on_action.clone();
    let copy_text = code.to_owned();
    let group: SharedString = format!("code{id}").into();
    let code_s = SharedString::from(code.to_owned());
    let code_el = match &cx.sel {
        Some(s) => SelText::new(None, StyledText::new(code_s.clone()), Some(s.seg(code_s, false))).into_any_element(),
        None => code_s.into_any_element(),
    };
    div()
        .id(("code", id))
        .group(group.clone())
        .relative()
        .w_full()
        .max_w(px(900.))
        .my(px(2.))
        .p(px(8.))
        .rounded(px(4.))
        .bg(p.code_bg)
        .border_1()
        .border_color(p.code_border)
        .font_family(cx.mono.clone())
        .text_size(px(cx.font_size * 0.875))
        .line_height(px(cx.font_size * 1.25))
        .text_color(p.text)
        .overflow_x_scroll()
        .child(code_el)
        .child(
            div()
                .id(("copy", id))
                .absolute()
                .top(px(4.))
                .right(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .bg(p.input)
                .text_size(px(11.))
                .text_color(p.text_muted)
                .invisible()
                .group_hover(group, |s| s.visible())
                .cursor_pointer()
                .hover(|s| s.text_color(p.text))
                .when_some(lang, |d, l| d.child(SharedString::from(l.to_owned())))
                .child(crate::icons::icon(crate::icons::COPY, 12., p.text_muted))
                .on_click(move |_, window, app| on(MdAction::Copy(copy_text.clone()), window, app)),
        )
        .into_any_element()
}

/// Plain text of an AST (copy text, reply previews, notifications).
pub fn plain(blocks: &[Block], store: &Store, guild: Option<Id>) -> String {
    fn inl(v: &[Inline], s: &Store, g: Option<Id>, out: &mut String) {
        for i in v {
            match i {
                Inline::Text(t) | Inline::Code(t) | Inline::Emoji(t) => out.push_str(t),
                Inline::Bold(v) | Inline::Italic(v) | Inline::Underline(v) | Inline::Strike(v) => inl(v, s, g, out),
                Inline::Spoiler(_) => out.push_str("[spoiler]"),
                Inline::LineBreak => out.push(' '),
                Inline::Link { url, label, .. } => match label {
                    Some(l) => inl(l, s, g, out),
                    None => out.push_str(url),
                },
                Inline::UserMention(u) => {
                    out.push('@');
                    out.push_str(&s.display_name(g, *u));
                }
                Inline::RoleMention(_) => out.push_str("@role"),
                Inline::ChannelMention(c) => {
                    out.push('#');
                    out.push_str(&s.channel_name(*c));
                }
                Inline::Everyone => out.push_str("@everyone"),
                Inline::Here => out.push_str("@here"),
                Inline::CustomEmoji { name, .. } => {
                    out.push(':');
                    out.push_str(name);
                    out.push(':');
                }
                Inline::Timestamp { unix, style } => out.push_str(&crate::fmt::timestamp_style(*unix, *style, false)),
                Inline::SlashCommand { name, .. } => {
                    out.push('/');
                    out.push_str(name);
                }
            }
        }
    }
    let mut out = String::new();
    for b in blocks {
        if !out.is_empty() {
            out.push(' ');
        }
        match b {
            Block::Paragraph(v) | Block::Heading(_, v) | Block::Subtext(v) => inl(v, store, guild, &mut out),
            Block::Quote(bs) => out.push_str(&plain(bs, store, guild)),
            Block::CodeBlock { code, .. } => out.push_str(code),
            Block::List { items, .. } => {
                for it in items {
                    out.push_str(&plain(it, store, guild));
                    out.push(' ');
                }
            }
        }
    }
    out
}

/// Does the AST contain a `<t:..:R>` (needs periodic redraw)?
pub fn has_relative_time(blocks: &[Block]) -> bool {
    fn inl(v: &[Inline]) -> bool {
        v.iter().any(|i| match i {
            Inline::Timestamp { style: 'R', .. } => true,
            Inline::Bold(v) | Inline::Italic(v) | Inline::Underline(v) | Inline::Strike(v) | Inline::Spoiler(v) => inl(v),
            _ => false,
        })
    }
    blocks.iter().any(|b| match b {
        Block::Paragraph(v) | Block::Heading(_, v) | Block::Subtext(v) => inl(v),
        Block::Quote(b) => has_relative_time(b),
        Block::List { items, .. } => items.iter().any(|i| has_relative_time(i)),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jumbo_detection() {
        let j = vec![Block::Paragraph(vec![
            Inline::CustomEmoji { id: Id(1), name: "a".into(), animated: false },
            Inline::Text(" ".into()),
            Inline::Emoji("🎉".into()),
        ])];
        assert!(is_jumbo(&j));
        let n = vec![Block::Paragraph(vec![Inline::Text("hi ".into()), Inline::Emoji("🎉".into())])];
        assert!(!is_jumbo(&n));
        assert!(is_jumbo(&[Block::Paragraph(vec![Inline::Text("🎉 🔥".into())])]));
    }
    #[test]
    fn word_split_rebases_ranges() {
        let mut r = Run::default();
        r.text = "ab cd".into();
        r.hl.push((1..4, HighlightStyle::default()));
        let w = split_words(r);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].text, "ab ");
        assert_eq!(w[0].hl[0].0, 1..3);
        assert_eq!(w[1].text, "cd");
        assert_eq!(w[1].hl[0].0, 0..1);
    }
    #[test]
    fn cache_reuses_until_edit() {
        let c = MdCache::default();
        let a = c.message(Id(1), "hi", None, None);
        let b = c.message(Id(1), "hi", None, None);
        assert!(Rc::ptr_eq(&a, &b));
        let d = c.message(Id(1), "hi there", Some("2026"), None);
        assert!(!Rc::ptr_eq(&a, &d));
    }
    #[test]
    fn plain_text() {
        let s = Store::default();
        let b = vec![Block::Paragraph(vec![Inline::Bold(vec![Inline::Text("x".into())]), Inline::Spoiler(vec![Inline::Text("y".into())])])];
        assert_eq!(plain(&b, &s, None), "x[spoiler]");
    }
}
