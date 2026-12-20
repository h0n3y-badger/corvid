//! Emoji picker: search, categories (recents, server emojis, unicode groups),
//! virtualized grid. Emits the picked emoji; the opener decides what to do.
// SPDX-License-Identifier: MIT

use crate::session::Session;
use crate::settings::UiSettings;
use crate::theme::pal;
use corvid_discord::model::{Emoji, Id};
use gpui::{div, img, prelude::*, px, uniform_list, AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, UniformListScrollHandle, Window};
use gpui_component::input::{Escape, Input, InputEvent, InputState};
use std::ops::Range;

pub struct EmojiPicked(pub Emoji);
pub struct PickerClosed;

#[derive(Clone)]
pub struct Item {
    pub emoji: Emoji,
    /// Shortcode-ish name for search and tooltips.
    pub name: String,
    pub url: Option<String>,
}

#[derive(Clone)]
enum Row {
    Header(SharedString),
    Items(Vec<Item>),
}

const PER_ROW: usize = 9;
const CELL: f32 = 40.;

pub struct EmojiPicker {
    session: Entity<Session>,
    search: Entity<InputState>,
    rows: Vec<Row>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    pub title: SharedString,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<EmojiPicked> for EmojiPicker {}
impl EventEmitter<PickerClosed> for EmojiPicker {}

impl Focusable for EmojiPicker {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

pub fn unicode(e: &emojis::Emoji) -> Item {
    Item {
        emoji: Emoji { name: Some(e.as_str().to_owned()), ..Default::default() },
        name: e.shortcode().unwrap_or(e.name()).to_owned(),
        url: None,
    }
}

/// Server emojis offered here: every server's with Nitro or FakeNitro (the
/// send path turns ones Discord would refuse into links), else this guild's
/// static ones. The current guild comes first.
pub fn custom(session: &Session, guild: Option<Id>, fake_nitro: bool) -> Vec<(String, Vec<Item>)> {
    let s = session.store();
    let nitro = s.has_nitro() || fake_nitro;
    let mut out: Vec<(String, Vec<Item>)> = vec![];
    let mut guilds: Vec<Id> = s.guilds.keys().copied().collect();
    guilds.sort_by_key(|g| (Some(*g) != guild, s.guilds.get(g).map(|x| x.name.to_lowercase())));
    for g in guilds {
        if !nitro && Some(g) != guild {
            continue;
        }
        let Some(gd) = s.guilds.get(&g) else { continue };
        let items: Vec<Item> = gd
            .emojis
            .iter()
            .filter(|e| e.available.unwrap_or(true) && (nitro || !e.animated))
            .map(|e| Item { emoji: e.clone(), name: e.name.clone().unwrap_or_default(), url: e.url(64) })
            .collect();
        if !items.is_empty() {
            out.push((gd.name.clone(), items));
        }
    }
    out
}

impl EmojiPicker {
    pub fn new(session: Entity<Session>, title: impl Into<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find the perfect emoji"));
        let sub = cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => this.rebuild(cx),
            InputEvent::PressEnter { .. } => {
                if let Some(Row::Items(items)) = this.rows.iter().find(|r| matches!(r, Row::Items(_))) {
                    if let Some(first) = items.first() {
                        cx.emit(EmojiPicked(first.emoji.clone()));
                    }
                }
            }
            _ => {}
        });
        let mut this = EmojiPicker { session, search, rows: vec![], scroll: UniformListScrollHandle::new(), focus: cx.focus_handle(), title: title.into(), _subs: vec![sub] };
        this.rebuild(cx);
        this.search.update(cx, |s, cx| s.focus(window, cx));
        this
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).value().trim().to_lowercase();
        let session = self.session.read(cx);
        let guild = session.nav.guild;
        let mut sections: Vec<(String, Vec<Item>)> = vec![];
        let customs = custom(session, guild, cx.global::<UiSettings>().fake_nitro.enabled);
        if q.is_empty() {
            let recents: Vec<Item> = cx
                .global::<UiSettings>()
                .recent_emoji
                .iter()
                .filter_map(|r| {
                    if let Some((name, id)) = r.split_once(':')
                        && let Ok(id) = id.parse::<u64>()
                    {
                        customs.iter().flat_map(|(_, v)| v.iter()).find(|i| i.emoji.id == Some(Id(id))).cloned().or_else(|| {
                            let _ = name;
                            None
                        })
                    } else {
                        emojis::get(r).map(unicode)
                    }
                })
                .collect();
            if !recents.is_empty() {
                sections.push(("Frequently used".into(), recents));
            }
            sections.extend(customs);
            for g in emojis::Group::iter() {
                let items: Vec<Item> = g.emojis().filter(|e| e.skin_tone().is_none_or(|t| t == emojis::SkinTone::Default)).map(unicode).collect();
                sections.push((format!("{g:?}").replace("And", " & "), items));
            }
        } else {
            let mut hits: Vec<(i32, Item)> = vec![];
            for (_, v) in &customs {
                for i in v {
                    if let Some(sc) = crate::fmt::fuzzy(&q, &i.name.to_lowercase()) {
                        hits.push((sc + 5, i.clone()));
                    }
                }
            }
            for e in emojis::iter() {
                if e.skin_tone().is_some_and(|t| t != emojis::SkinTone::Default) {
                    continue;
                }
                let best = e.shortcodes().chain(std::iter::once(e.name())).filter_map(|n| crate::fmt::fuzzy(&q, &n.to_lowercase())).max();
                if let Some(sc) = best {
                    hits.push((sc, unicode(e)));
                }
            }
            hits.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
            hits.truncate(PER_ROW * 12);
            sections.push(("Results".into(), hits.into_iter().map(|(_, i)| i).collect()));
        }
        let mut rows = vec![];
        for (title, items) in sections {
            rows.push(Row::Header(title.to_uppercase().into()));
            for chunk in items.chunks(PER_ROW) {
                rows.push(Row::Items(chunk.to_vec()));
            }
        }
        self.rows = rows;
        cx.notify();
    }

    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        match &self.rows[ix] {
            Row::Header(t) => div().h(px(CELL)).flex().items_end().pb(px(4.)).px(px(8.)).text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(p.text_muted).child(t.clone()).into_any_element(),
            Row::Items(items) => {
                let images = self.session.read(cx).images.read(cx);
                let mut row = div().h(px(CELL)).flex().flex_row().px(px(4.));
                for (i, it) in items.iter().enumerate() {
                    let content: AnyElement = match &it.url {
                        Some(u) => match images.get(u) {
                            Some(l) => img(l.image).size(px(28.)).into_any_element(),
                            None => div().size(px(28.)).into_any_element(),
                        },
                        None => div().text_size(px(26.)).line_height(px(32.)).child(SharedString::from(it.emoji.name.clone().unwrap_or_default())).into_any_element(),
                    };
                    let e = it.emoji.clone();
                    let tip: SharedString = format!(":{}:", it.name).into();
                    row = row.child(
                        div()
                            .id(("emoji", ix * PER_ROW + i))
                            .size(px(CELL))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .child(content)
                            .tooltip(crate::ui::widgets::tooltip(tip))
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(EmojiPicked(e.clone())))),
                    );
                }
                row.into_any_element()
            }
        }
    }
}

impl Render for EmojiPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = pal(cx);
        let n = self.rows.len();
        div()
            .track_focus(&self.focus)
            .key_context("Overlay")
            .on_action(cx.listener(|_, _: &crate::ui::actions::CloseOverlay, _, cx| cx.emit(PickerClosed)))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.stop_propagation();
                cx.emit(PickerClosed)
            }))
            .w(px(CELL * PER_ROW as f32 + 24.))
            .h(px(420.))
            .flex()
            .flex_col()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.elevated)
            .shadow_lg()
            .occlude()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .p(px(8.))
                    .child(div().flex_1().child(Input::new(&self.search).cleanable(true)))
                    .child(crate::ui::widgets::icon_button("close-picker", crate::icons::X, 16., p.text_muted, p.hover, "Close (Esc)", cx.listener(|_, _, _, cx| cx.emit(PickerClosed)))),
            )
            .child(div().px(px(10.)).text_size(px(11.)).text_color(p.text_faint).child(self.title.clone()))
            .child(
                uniform_list("emoji-grid", n, cx.processor(|this, range: Range<usize>, _window, cx| range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()))
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .px(px(4.))
                    .pb(px(8.)),
            )
    }
}
