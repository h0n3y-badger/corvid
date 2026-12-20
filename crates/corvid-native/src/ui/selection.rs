//! Text selection in the message list, like Discord's: drag to select (also
//! across messages), double-click selects a word, triple-click a block,
//! Shift+click extends, Ctrl+C copies.
//!
//! State lives in `ChatView` (`Selection`), not in elements, so it survives
//! the virtualized list re-rendering rows. Endpoints are (message id, text
//! segment ordinal within the message, byte offset). Markdown text runs and
//! custom emoji register as segments while rendering (`SelCtx`), and record
//! their bounds + text layout when prepainted, which is what mouse events
//! hit-test against. The highlight is painted between the run backgrounds
//! and the glyphs, from the shared state, so a selection change only needs a
//! redraw.
// SPDX-License-Identifier: MIT

use crate::ui::chat::{ChatView, Row};
use corvid_discord::model::Id;
use gpui::{
    canvas, fill, point, prelude::*, px, AnyElement, App, Bounds, Context, CursorStyle, DispatchPhase, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    SharedString, StyledText, Task, TextLayout, Window,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

/// A selection endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pos {
    pub msg: Id,
    /// Text segment within the message, in render order.
    pub ord: u32,
    /// Byte offset into the segment's text.
    pub off: usize,
}

/// Comparable endpoint: (row index, ordinal, offset).
type Key = (usize, u32, usize);

/// A segment drawn this frame.
struct Painted {
    row: usize,
    msg: Id,
    ord: u32,
    bounds: Bounds<Pixels>,
    /// `None`: an atomic segment (custom emoji).
    layout: Option<TextLayout>,
    text: SharedString,
}

struct SegInfo {
    block: u32,
    text: SharedString,
    /// Selected whole (custom emoji).
    atomic: bool,
}

#[derive(Default)]
struct MsgSegs {
    segs: Vec<SegInfo>,
    block: u32,
}

#[derive(Default)]
pub struct SelShared {
    anchor: Option<Pos>,
    focus: Option<Pos>,
    /// Normalized (start, end), resolved against the current rows.
    range: Option<(Key, Key)>,
    painted: Vec<Painted>,
    /// Segment texts of rendered messages (copy text for rows scrolled away).
    texts: HashMap<Id, MsgSegs>,
    dragging: bool,
    /// The current/last press dragged or multi-clicked: its click is swallowed.
    moved: bool,
    scrolling: bool,
    down_at: Point<Pixels>,
    last_mouse: Point<Pixels>,
}

pub type Shared = Rc<RefCell<SelShared>>;

/// ChatView's selection state.
#[derive(Default)]
pub struct Selection {
    pub(crate) shared: Shared,
    scroll: Option<Task<()>>,
}

impl Selection {
    /// Channel switch: nothing selected, nothing remembered.
    pub fn reset(&mut self) {
        let mut s = self.shared.borrow_mut();
        s.anchor = None;
        s.focus = None;
        s.range = None;
        s.texts.clear();
        s.painted.clear();
        s.dragging = false;
    }
}

/// Per-message registration context, handed to markdown rendering.
#[derive(Clone)]
pub struct SelCtx {
    shared: Shared,
    row: usize,
    msg: Id,
    color: Hsla,
}

/// Identity of one rendered segment.
#[derive(Clone)]
pub struct SegKey {
    shared: Shared,
    row: usize,
    msg: Id,
    ord: u32,
    color: Hsla,
    text: SharedString,
}

impl SelCtx {
    /// A new block (paragraph, code block, list item...): copy puts a
    /// newline between blocks, triple-click selects one.
    pub fn block(&self) {
        if let Some(m) = self.shared.borrow_mut().texts.get_mut(&self.msg) {
            m.block += 1;
        }
    }

    pub fn seg(&self, text: SharedString, atomic: bool) -> SegKey {
        let mut s = self.shared.borrow_mut();
        let m = s.texts.entry(self.msg).or_default();
        let ord = m.segs.len() as u32;
        m.segs.push(SegInfo { block: m.block, text: text.clone(), atomic });
        SegKey { shared: self.shared.clone(), row: self.row, msg: self.msg, ord, color: self.color, text }
    }
}

impl SegKey {
    fn register(&self, bounds: Bounds<Pixels>, layout: Option<TextLayout>) {
        self.shared.borrow_mut().painted.push(Painted { row: self.row, msg: self.msg, ord: self.ord, bounds, layout, text: self.text.clone() });
    }

    fn range(&self) -> Option<Range<usize>> {
        self.shared.borrow().seg_range(self.row, self.ord, self.text.len())
    }
}

fn hdist(b: &Bounds<Pixels>, x: Pixels) -> f32 {
    if x < b.left() {
        f32::from(b.left() - x)
    } else if x > b.right() {
        f32::from(x - b.right())
    } else {
        0.
    }
}

fn floor_boundary(t: &str, mut i: usize) -> usize {
    i = i.min(t.len());
    while !t.is_char_boundary(i) {
        i -= 1;
    }
    i
}

impl Painted {
    /// (closest boundary, index of the character under the point).
    fn offsets_at(&self, p: Point<Pixels>) -> (usize, usize) {
        let len = self.text.len();
        let Some(l) = &self.layout else {
            return if p.x < self.bounds.center().x { (0, 0) } else { (len, 0) };
        };
        let (raw, inside) = match l.index_for_position(p) {
            Ok(i) => (i, true),
            Err(i) => (i, false),
        };
        let raw = floor_boundary(&self.text, raw);
        let mut closest = raw;
        if inside && let Some(c) = self.text[raw..].chars().next() {
            let next = raw + c.len_utf8();
            if let (Some(a), Some(b)) = (l.position_for_index(raw), l.position_for_index(next))
                && a.y == b.y
                && p.x > a.x + (b.x - a.x) / 2.
            {
                closest = next;
            }
        }
        (closest, raw)
    }
}

/// Which characters make a word for double-click.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

/// The word (or single non-word character) at byte `off`.
pub fn word_at(t: &str, off: usize) -> Range<usize> {
    let off = floor_boundary(t, off);
    let Some(c) = t[off..].chars().next().or_else(|| t[..off].chars().next_back()) else { return off..off };
    if !is_word(c) {
        let start = if t[off..].is_empty() { off - c.len_utf8() } else { off };
        return start..start + c.len_utf8();
    }
    let start = t[..off].char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map(|(i, _)| i).unwrap_or(off);
    let end = off + t[off..].chars().take_while(|c| is_word(*c)).map(char::len_utf8).sum::<usize>();
    start..end
}

impl SelShared {
    fn resolve(&mut self, index: &HashMap<Id, usize>) {
        self.range = None;
        let (Some(a), Some(f)) = (self.anchor, self.focus) else { return };
        let (Some(&ra), Some(&rf)) = (index.get(&a.msg), index.get(&f.msg)) else {
            self.anchor = None;
            self.focus = None;
            return;
        };
        let (ka, kf) = ((ra, a.ord, a.off), (rf, f.ord, f.off));
        if ka != kf {
            self.range = Some((ka.min(kf), ka.max(kf)));
        }
    }

    /// The selected bytes of a segment.
    fn seg_range(&self, row: usize, ord: u32, len: usize) -> Option<Range<usize>> {
        let ((sr, so, soff), (er, eo, eoff)) = self.range?;
        let k = (row, ord);
        if k < (sr, so) || k > (er, eo) {
            return None;
        }
        let s = if k == (sr, so) { soff.min(len) } else { 0 };
        let e = if k == (er, eo) { eoff.min(len) } else { len };
        (s < e).then_some(s..e)
    }

    /// Hit-test the segments drawn last frame: (position, character index
    /// under the point, whether the point is on a line of text).
    fn hit(&self, p: Point<Pixels>) -> Option<(Pos, usize, bool)> {
        let pos = |s: &Painted, q: Point<Pixels>| {
            let (off, raw) = s.offsets_at(q);
            (Pos { msg: s.msg, ord: s.ord, off }, raw)
        };
        if let Some(s) = self.painted.iter().find(|s| s.bounds.contains(&p)) {
            let (a, raw) = pos(s, p);
            return Some((a, raw, true));
        }
        // Beside a line of text: the nearest segment on that line.
        let band = self
            .painted
            .iter()
            .filter(|s| p.y >= s.bounds.top() && p.y < s.bounds.bottom())
            .min_by(|a, b| hdist(&a.bounds, p.x).total_cmp(&hdist(&b.bounds, p.x)));
        if let Some(s) = band {
            let q = point(p.x.clamp(s.bounds.left(), (s.bounds.right() - px(0.5)).max(s.bounds.left())), p.y);
            let (a, raw) = pos(s, q);
            return Some((a, raw, true));
        }
        // Between lines: the start of the next segment down, else the end
        // of the last one.
        if let Some(s) = self.painted.iter().filter(|s| s.bounds.top() > p.y).min_by_key(|s| (s.row, s.ord)) {
            return Some((Pos { msg: s.msg, ord: s.ord, off: 0 }, 0, false));
        }
        let s = self.painted.iter().max_by_key(|s| (s.row, s.ord))?;
        Some((Pos { msg: s.msg, ord: s.ord, off: s.text.len() }, 0, false))
    }

    fn seg_text(&self, p: Pos) -> Option<&SegInfo> {
        self.texts.get(&p.msg)?.segs.get(p.ord as usize)
    }

    fn word(&self, p: Pos, raw: usize) -> (Pos, Pos) {
        let Some(seg) = self.seg_text(p) else { return (p, p) };
        // Atomic (emoji) segments: the whole thing.
        let r = if seg.atomic {
            0..seg.text.len()
        } else {
            word_at(&seg.text, raw)
        };
        (Pos { off: r.start, ..p }, Pos { off: r.end, ..p })
    }

    fn block(&self, p: Pos) -> (Pos, Pos) {
        let Some(m) = self.texts.get(&p.msg) else { return (p, p) };
        let Some(b) = m.segs.get(p.ord as usize).map(|s| s.block) else { return (p, p) };
        let first = m.segs.iter().position(|s| s.block == b).unwrap_or(0);
        let last = m.segs.iter().rposition(|s| s.block == b).unwrap_or(first);
        (Pos { msg: p.msg, ord: first as u32, off: 0 }, Pos { msg: p.msg, ord: last as u32, off: m.segs[last].text.len() })
    }

    fn visible(&self) -> bool {
        self.anchor.is_some() && self.anchor != self.focus
    }
}

const DRAG_SLOP: f32 = 3.;
const EDGE: f32 = 28.;

impl ChatView {
    /// Start registering a message's text (call once per render of the row).
    pub(crate) fn sel_ctx(&self, msg: Id, cx: &App) -> Option<SelCtx> {
        let row = *self.index.get(&msg)?;
        let mut s = self.sel.shared.borrow_mut();
        if s.texts.len() > 4000 {
            s.texts.clear();
        }
        s.texts.insert(msg, MsgSegs::default());
        Some(SelCtx { shared: self.sel.shared.clone(), row, msg, color: crate::theme::pal(cx).accent.opacity(0.35) })
    }

    /// Start of a ChatView render: forget last frame's geometry, re-resolve
    /// the range against the current rows.
    pub(crate) fn sel_begin_frame(&mut self) {
        let s = &mut *self.sel.shared.borrow_mut();
        s.painted.clear();
        s.resolve(&self.index);
    }

    pub(crate) fn sel_mouse_down(&mut self, ev: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let notify = {
            let s = &mut *self.sel.shared.borrow_mut();
            let before = (s.anchor, s.focus, s.visible());
            s.moved = false;
            s.dragging = false;
            match s.hit(ev.position) {
                Some((pos, raw, true)) => {
                    let (a, f) = match ev.click_count {
                        1 if ev.modifiers.shift && s.anchor.is_some() => (s.anchor.unwrap_or(pos), pos),
                        1 => (pos, pos),
                        2 => {
                            s.moved = true;
                            s.word(pos, raw)
                        }
                        _ => {
                            s.moved = true;
                            s.block(pos)
                        }
                    };
                    s.anchor = Some(a);
                    s.focus = Some(f);
                    s.dragging = ev.click_count == 1;
                    s.down_at = ev.position;
                    s.last_mouse = ev.position;
                }
                _ => {
                    s.anchor = None;
                    s.focus = None;
                }
            }
            (before.2 || s.visible()) && (before.0, before.1) != (s.anchor, s.focus)
        };
        if notify {
            cx.notify();
        }
    }

    /// Mouse moved with a drag in progress (anywhere in the window).
    pub(crate) fn sel_drag(&mut self, p: Point<Pixels>, cx: &mut Context<Self>) {
        let changed = {
            let s = &mut *self.sel.shared.borrow_mut();
            if !s.dragging {
                return;
            }
            s.last_mouse = p;
            let d = p - s.down_at;
            if !s.moved && f32::from(d.x).hypot(f32::from(d.y)) < DRAG_SLOP {
                return;
            }
            s.moved = true;
            match s.hit(p) {
                Some((pos, _, _)) if s.focus != Some(pos) => {
                    s.focus = Some(pos);
                    true
                }
                _ => false,
            }
        };
        self.sel_autoscroll(cx);
        if changed {
            cx.notify();
        }
    }

    /// Clicked outside the message list: drop the selection.
    pub(crate) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let s = &mut *self.sel.shared.borrow_mut();
        let was = s.visible();
        s.anchor = None;
        s.focus = None;
        s.range = None;
        s.dragging = false;
        if was {
            cx.notify();
        }
    }

    /// Scroll speed while dragging near/past the list's top or bottom edge.
    fn edge_delta(&self, p: Point<Pixels>) -> f32 {
        let vb = self.list.viewport_bounds();
        if vb.size.height <= px(0.) {
            return 0.;
        }
        let top = f32::from(p.y - vb.top());
        let bottom = f32::from(vb.bottom() - p.y);
        if top < EDGE {
            -((EDGE - top) * 0.6).clamp(2., 60.)
        } else if bottom < EDGE {
            ((EDGE - bottom) * 0.6).clamp(2., 60.)
        } else {
            0.
        }
    }

    fn sel_autoscroll(&mut self, cx: &mut Context<Self>) {
        let p = {
            let s = self.sel.shared.borrow();
            if s.scrolling || !s.moved {
                return;
            }
            s.last_mouse
        };
        if self.edge_delta(p) == 0. {
            return;
        }
        self.sel.shared.borrow_mut().scrolling = true;
        self.sel.scroll = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(16)).await;
            let go = this
                .update(cx, |this, cx| {
                    let (dragging, p) = {
                        let s = this.sel.shared.borrow();
                        (s.dragging, s.last_mouse)
                    };
                    let dy = this.edge_delta(p);
                    if !dragging || dy == 0. {
                        this.sel.shared.borrow_mut().scrolling = false;
                        return false;
                    }
                    this.list.scroll_by(px(dy));
                    // Last frame's geometry, a frame behind the scroll.
                    let s = &mut *this.sel.shared.borrow_mut();
                    if let Some((pos, _, _)) = s.hit(p) {
                        s.focus = Some(pos);
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !go {
                break;
            }
        }));
    }

    /// The selected text: plain, blocks and messages on their own lines,
    /// custom emoji as `:name:`, mentions as shown.
    pub(crate) fn selected_text(&self, cx: &App) -> String {
        let s = &mut *self.sel.shared.borrow_mut();
        s.resolve(&self.index);
        let Some(((sr, ..), (er, ..))) = s.range else { return String::new() };
        let mut out = String::new();
        let mut last: Option<(usize, u32)> = None;
        let mut sep = |out: &mut String, cur: (usize, u32)| {
            if last.is_some_and(|l| l != cur) && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            last = Some(cur);
        };
        for row in sr..=er.min(self.rows.len().saturating_sub(1)) {
            let Some(Row::Msg { id, .. }) = self.rows.get(row).copied() else { continue };
            match s.texts.get(&id) {
                Some(m) => {
                    for (ord, seg) in m.segs.iter().enumerate() {
                        if let Some(r) = s.seg_range(row, ord as u32, seg.text.len())
                            && let Some(t) = seg.text.get(r)
                        {
                            sep(&mut out, (row, seg.block));
                            out.push_str(t);
                        }
                    }
                }
                // Never drawn (scrolled past too fast): its raw content.
                None if row > sr && row < er => {
                    if let Some(m) = self.message(id, cx).filter(|m| !m.content.is_empty()) {
                        sep(&mut out, (row, 0));
                        out.push_str(&m.content);
                    }
                }
                None => {}
            }
        }
        out.replace('\u{2009}', "")
    }

    /// Ctrl+C: copy the selection. False when nothing is selected.
    pub(crate) fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let t = self.selected_text(cx);
        if t.is_empty() {
            return false;
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(t));
        true
    }

    /// A key pressed with focus in the chat (the composer): anything but
    /// copying or paging ends the selection, so the composer's own
    /// selection gets Ctrl+C again.
    pub(crate) fn sel_key(&mut self, ev: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let keep = matches!(k.key.as_str(), "pageup" | "pagedown" | "control" | "shift" | "alt" | "super" | "platform" | "function")
            || ((k.modifiers.control || k.modifiers.platform) && k.key == "c");
        if !keep {
            self.clear_selection(cx);
        }
    }

    /// Window-level drag tracking (moves/releases outside the list too).
    /// Goes first in the list wrapper so text elements see mouse-ups first.
    pub(crate) fn sel_layer(&self, cx: &Context<Self>) -> AnyElement {
        let shared = self.sel.shared.clone();
        let weak = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let (s1, w1) = (shared.clone(), weak.clone());
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && s1.borrow().dragging {
                        // Released outside the window (no mouse-up seen).
                        if e.pressed_button != Some(MouseButton::Left) {
                            s1.borrow_mut().dragging = false;
                            return;
                        }
                        let _ = w1.update(cx, |this, cx| this.sel_drag(e.position, cx));
                    }
                });
                let s2 = shared.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, _| {
                    if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                        s2.borrow_mut().dragging = false;
                    }
                });
            },
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    /// Tests: text segments drawn last frame (message, bounds, text).
    #[cfg(test)]
    pub(crate) fn painted_segments(&self) -> Vec<(Id, Bounds<Pixels>, String)> {
        self.sel.shared.borrow().painted.iter().map(|p| (p.msg, p.bounds, p.text.to_string())).collect()
    }
}

// ---- elements ----

type ClickFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// A markdown text run: selectable (when `seg` is set) and with clickable
/// ranges (links, mentions, spoilers) that ignore presses that dragged.
pub struct SelText {
    id: Option<ElementId>,
    text: StyledText,
    seg: Option<SegKey>,
    clicks: Vec<Range<usize>>,
    on_click: Option<ClickFn>,
}

impl SelText {
    /// `id` is needed for clickable ranges.
    pub fn new(id: Option<ElementId>, text: StyledText, seg: Option<SegKey>) -> Self {
        SelText { id, text, seg, clicks: vec![], on_click: None }
    }

    pub fn on_click(mut self, ranges: Vec<Range<usize>>, f: impl Fn(usize, &mut Window, &mut App) + 'static) -> Self {
        self.clicks = ranges;
        self.on_click = Some(Rc::new(f));
        self
    }
}

#[derive(Default)]
struct ClickState {
    down: Rc<Cell<Option<usize>>>,
}

impl Element for SelText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        self.id.clone()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, inspector_id: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        self.text.request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, inspector_id: Option<&InspectorElementId>, bounds: Bounds<Pixels>, state: &mut (), window: &mut Window, cx: &mut App) -> Hitbox {
        self.text.prepaint(None, inspector_id, bounds, state, window, cx);
        if let Some(seg) = &self.seg {
            seg.register(bounds, Some(self.text.layout().clone()));
        }
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(&mut self, global_id: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), hitbox: &mut Hitbox, window: &mut Window, cx: &mut App) {
        let layout = self.text.layout().clone();
        let over_click = !self.clicks.is_empty() && hitbox.is_hovered(window) && layout.index_for_position(window.mouse_position()).is_ok_and(|ix| self.clicks.iter().any(|r| r.contains(&ix)));
        if over_click {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        } else if self.seg.is_some() {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }
        if let (Some(gid), Some(on_click)) = (global_id, self.on_click.take()) {
            let ranges = std::mem::take(&mut self.clicks);
            let shared = self.seg.as_ref().map(|s| s.shared.clone());
            window.with_element_state::<ClickState, _>(gid, |state, window| {
                let state = state.unwrap_or_default();
                {
                    let (layout, hitbox, down) = (layout.clone(), hitbox.clone(), state.down.clone());
                    window.on_mouse_event(move |e: &MouseDownEvent, phase, window, _| {
                        if phase == DispatchPhase::Bubble && e.button == MouseButton::Left && hitbox.is_hovered(window) {
                            down.set(layout.index_for_position(e.position).ok());
                        }
                    });
                }
                {
                    let (layout, hitbox, down) = (layout.clone(), hitbox.clone(), state.down.clone());
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                        if phase != DispatchPhase::Bubble || e.button != MouseButton::Left {
                            return;
                        }
                        let Some(d) = down.take() else { return };
                        if !hitbox.is_hovered(window) || shared.as_ref().is_some_and(|s| s.borrow().moved) {
                            return;
                        }
                        if let Ok(u) = layout.index_for_position(e.position) {
                            for (i, r) in ranges.iter().enumerate() {
                                if r.contains(&d) && r.contains(&u) {
                                    on_click(i, window, cx);
                                }
                            }
                        }
                    });
                }
                ((), state)
            });
        }
        let _ = layout.paint_background(window, cx);
        if let Some(seg) = &self.seg
            && let Some(r) = seg.range()
        {
            paint_range(&layout, r, seg.color, window);
        }
        let _ = layout.paint_foreground(window, cx);
    }
}

/// Selection quads for bytes `r` of a laid-out text.
fn paint_range(layout: &TextLayout, r: Range<usize>, color: Hsla, window: &mut Window) {
    let b = layout.bounds();
    let lh = layout.line_height();
    let ps = layout.position_for_index(r.start).unwrap_or(b.origin);
    let pe = layout.position_for_index(r.end).unwrap_or(point(b.right(), (b.bottom() - lh).max(b.top())));
    let mut quad = |x0: Pixels, x1: Pixels, y: Pixels| {
        if x1 > x0 {
            window.paint_quad(fill(Bounds::from_corners(point(x0, y), point(x1, y + lh)), color));
        }
    };
    if ps.y == pe.y {
        quad(ps.x, pe.x, ps.y);
        return;
    }
    quad(ps.x, b.right(), ps.y);
    let mut y = ps.y + lh;
    while y + lh / 2. <= pe.y {
        quad(b.left(), b.right(), y);
        y += lh;
    }
    quad(b.left(), pe.x, pe.y);
}

/// An atomic selectable element (custom emoji): selected whole, copied as
/// its segment text.
pub struct SelAtom {
    child: AnyElement,
    seg: SegKey,
}

impl SelAtom {
    pub fn new(child: AnyElement, seg: SegKey) -> Self {
        SelAtom { child, seg }
    }
}

impl Element for SelAtom {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) {
        self.child.prepaint(window, cx);
        self.seg.register(bounds, None);
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut App) {
        self.child.paint(window, cx);
        if self.seg.range().is_some() {
            window.paint_quad(fill(bounds, self.seg.color));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        let t = "hello, wörld_1 x";
        assert_eq!(&t[word_at(t, 1)], "hello");
        assert_eq!(&t[word_at(t, 5)], ",");
        assert_eq!(&t[word_at(t, 8)], "wörld_1");
        assert_eq!(&t[word_at(t, t.len())], "x");
        assert_eq!(word_at("", 0), 0..0);
    }

    fn shared_with(range: (Key, Key)) -> SelShared {
        SelShared { range: Some(range), ..Default::default() }
    }

    #[test]
    fn segment_ranges() {
        let s = shared_with(((1, 2, 3), (4, 0, 2)));
        assert_eq!(s.seg_range(1, 2, 10), Some(3..10));
        assert_eq!(s.seg_range(1, 1, 10), None);
        assert_eq!(s.seg_range(2, 0, 5), Some(0..5));
        assert_eq!(s.seg_range(4, 0, 5), Some(0..2));
        assert_eq!(s.seg_range(4, 1, 5), None);
        let one = shared_with(((1, 0, 2), (1, 0, 4)));
        assert_eq!(one.seg_range(1, 0, 10), Some(2..4));
    }
}
