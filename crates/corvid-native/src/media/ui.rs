//! GPUI pieces of inline media, as `ChatView` methods: gifv frames, the
//! video box with controls, audio and voice-message players, and the
//! fullscreen theater.
// SPDX-License-Identifier: MIT

use super::hub::{Spec, View};
use super::{bars, decode_waveform, fmt_time, Kind, MediaKey, PlayState, Source};
use crate::icons;
use crate::images::Images;
use crate::theme::Pal;
use crate::ui::chat::{ChatView, MsgAction};
use crate::ui::widgets::{icon_button, tooltip};
use corvid_discord::model::{Attachment, Id};
use gpui::{
    anchored, canvas, deferred, div, img, point, prelude::*, px, relative, svg, Animation, AnimationExt, AnyElement, App, Bounds, Context, FontWeight,
    Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, Pixels, RenderImage, SharedString, Transformation, Window,
};
use std::sync::Arc;
use std::time::Duration;

const MAXIMIZE: &str = "icons/maximize.svg";
const MINIMIZE: &str = "icons/minimize.svg";
const LOADER: &str = "icons/loader-circle.svg";

/// Per-message inputs for media rendering.
#[derive(Clone, Copy)]
pub struct MediaCtx {
    /// Window scale factor (render sizes are device pixels).
    pub scale: f32,
    /// GIFs play: autoplay setting on and the window focused.
    pub autoplay: bool,
    /// The message row is hovered (GIFs play on hover when autoplay is off).
    pub hovered: bool,
    pub demo: bool,
    /// libmpv present and a usable network route.
    pub available: bool,
}

impl MediaCtx {
    pub fn gifs_play(&self) -> bool {
        self.autoplay || self.hovered
    }
    pub fn px_of(&self, v: f32) -> u32 {
        (v * self.scale).round().max(2.) as u32
    }
}

/// Clicks on media controls.
#[derive(Clone, Debug)]
pub enum MediaAct {
    Start(Spec),
    Toggle(Spec),
    Seek(MediaKey, f64),
    Volume(MediaKey, f64),
    Mute(MediaKey),
    Speed(MediaKey),
    /// Open the fullscreen theater: (spec, source aspect w×h).
    Theater(Spec, (u32, u32)),
    CloseTheater,
}

/// A playable source for `url` (Discord CDN only); demo mode swaps in a
/// synthetic one of the same shape.
pub fn source(url: &str, kind: Kind, mc: &MediaCtx, seed: u64, w: u32, h: u32, secs: f64) -> Option<Source> {
    let real = Source::url(url)?;
    Some(if mc.demo { Source::demo(kind, seed, w, h, secs) } else { real })
}

fn black(a: f32) -> Hsla {
    gpui::black().opacity(a)
}

fn white(a: f32) -> Hsla {
    gpui::white().opacity(a)
}

fn spinner(size: f32, color: Hsla) -> AnyElement {
    svg()
        .path(LOADER)
        .size(px(size))
        .text_color(color)
        .with_animation("media-spin", Animation::new(Duration::from_millis(900)).repeat(), |s, t| s.with_transformation(Transformation::rotate(gpui::radians(t * std::f32::consts::TAU))))
        .into_any_element()
}

impl ChatView {
    /// An invisible 1 px child whose paint records that the item is on
    /// screen (list rows measured but not painted don't count).
    pub(crate) fn media_marker(&self, key: MediaKey) -> AnyElement {
        let hub = self.media.borrow();
        let painted = hub.painted_set();
        let wake = hub.wants_start(&key).then(|| hub.wake_sender());
        canvas(
            |_, _, _| {},
            move |_, _, _, _| {
                if painted.borrow_mut().insert(key)
                    && let Some(w) = &wake
                {
                    let _ = w.try_send(());
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size(px(1.))
        .into_any_element()
    }

    pub(crate) fn media_touch(&self, spec: &Spec, mc: &MediaCtx) -> View {
        if !mc.available {
            return View::default();
        }
        let want = spec.kind == Kind::Gifv && mc.gifs_play();
        self.media.borrow_mut().touch(spec, want, false)
    }

    pub(crate) fn media_act(&mut self, a: MediaAct, window: &mut Window, cx: &mut Context<Self>) {
        {
            let mut hub = self.media.borrow_mut();
            match &a {
                MediaAct::Start(s) => hub.start(s),
                MediaAct::Toggle(s) => hub.toggle(s),
                MediaAct::Seek(k, f) => hub.seek_frac(k, *f),
                MediaAct::Volume(k, v) => hub.set_volume(k, *v),
                MediaAct::Mute(k) => hub.toggle_mute(k),
                MediaAct::Speed(k) => hub.cycle_speed(k),
                MediaAct::Theater(s, _) => {
                    if !hub.is_active(&s.key) {
                        hub.start(s);
                    }
                    hub.theater = Some(s.key);
                }
                MediaAct::CloseTheater => hub.theater = None,
            }
        }
        match a {
            MediaAct::Theater(s, aspect) => {
                self.theater = Some((s, aspect));
                self.theater_focus.focus(window, cx);
            }
            MediaAct::CloseTheater => {
                self.theater = None;
                if self.made_fullscreen {
                    self.made_fullscreen = false;
                    if window.is_fullscreen() {
                        window.toggle_fullscreen();
                    }
                }
                self.focus_composer(window, cx);
            }
            _ => {}
        }
        cx.notify();
    }

    fn act_fn(&self, a: MediaAct, cx: &Context<Self>) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.media_act(a.clone(), window, cx)
        })
    }

    fn media_btn(&self, id: impl Into<gpui::ElementId>, icon: &'static str, size: f32, color: Hsla, a: MediaAct, cx: &Context<Self>) -> AnyElement {
        div()
            .id(id.into())
            .flex_none()
            .size(px(size + 10.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(white(0.12)))
            .child(icons::icon(icon, size, color))
            .on_click(self.act_fn(a, cx))
            .into_any_element()
    }

    /// A horizontal track; clicks/drags report the fraction to `to_act`.
    #[allow(clippy::too_many_arguments)]
    fn track(&self, id: impl Into<gpui::ElementId>, key: MediaKey, slot: u8, frac: f32, fg: Hsla, bg: Hsla, to_act: fn(MediaKey, f64) -> MediaAct, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let rects = self.media_rects.clone();
        let (r1, r2) = (rects.clone(), rects.clone());
        let frac_of = move |rects: &std::cell::RefCell<std::collections::HashMap<(MediaKey, u8), Bounds<Pixels>>>, x: Pixels| {
            rects.borrow().get(&(key, slot)).map(|b| ((x - b.origin.x) / b.size.width.max(px(1.))).clamp(0., 1.) as f64)
        };
        div()
            .id(id.into())
            .relative()
            .h(px(16.))
            .flex()
            .items_center()
            .cursor_pointer()
            .child(div().w_full().h(px(4.)).rounded_full().bg(bg).child(div().h_full().w(relative(frac.clamp(0., 1.))).rounded_full().bg(fg)))
            .child(
                canvas(move |b, _, _| {
                    rects.borrow_mut().insert((key, slot), b);
                }, |_, _, _, _| {})
                .absolute()
                .inset_0(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if let Some(f) = frac_of(&r1, ev.position.x) {
                        this.media_act(to_act(key, f), window, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, window, cx| {
                if ev.pressed_button == Some(MouseButton::Left)
                    && let Some(f) = frac_of(&r2, ev.position.x)
                {
                    this.media_act(to_act(key, f), window, cx);
                }
            }))
            .on_click(|_, _, cx| cx.stop_propagation())
    }

    /// Play/pause · time · seek · volume · fullscreen.
    fn controls(&self, spec: &Spec, st: &PlayState, aspect: (u32, u32), theater: bool, cx: &Context<Self>) -> AnyElement {
        let key = spec.key;
        let p = crate::theme::pal(cx);
        let dur = st.duration.unwrap_or(0.);
        let frac = if dur > 0. { (st.pos / dur) as f32 } else { 0. };
        let playing = !st.paused && !st.eof;
        let vol = if st.muted { 0. } else { st.volume as f32 / 100. };
        let time: SharedString = format!("{} / {}", fmt_time(st.pos), fmt_time(dur)).into();
        div()
            .id(("media-ctl", key.1))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .px(px(8.))
            .h(px(38.))
            .bg(black(0.6))
            .text_color(gpui::white())
            .text_size(px(12.))
            .child(self.media_btn(("ctl-play", key.1), if playing { icons::PAUSE } else { icons::PLAY }, 16., gpui::white(), MediaAct::Toggle(spec.clone()), cx))
            .child(div().flex_none().child(time))
            .child(self.track(("ctl-seek", key.1), key, 0, frac, p.accent, white(0.3), MediaAct::Seek, cx).flex_1())
            .child(self.media_btn(("ctl-mute", key.1), if vol == 0. { icons::VOLUME_X } else { icons::VOLUME }, 16., gpui::white(), MediaAct::Mute(key), cx))
            .child(self.track(("ctl-vol", key.1), key, 1, vol, gpui::white(), white(0.3), |k, f| MediaAct::Volume(k, f * 100.), cx).w(px(56.)).flex_none())
            .child(self.media_btn(
                ("ctl-full", key.1),
                if theater { MINIMIZE } else { MAXIMIZE },
                16.,
                gpui::white(),
                if theater { MediaAct::CloseTheater } else { MediaAct::Theater(spec.clone(), aspect) },
                cx,
            ))
            .on_click(|_, _, cx| cx.stop_propagation())
            .into_any_element()
    }

    /// A gifv (Tenor/Giphy/Klipy MP4 "GIF"): muted, looping, autoplays while
    /// visible. `poster`: the embed thumbnail.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn gifv_box(&self, mc: &MediaCtx, p: &Pal, spec: Option<Spec>, poster: Option<Arc<RenderImage>>, dw: f32, dh: f32, aspect: (u32, u32), fallback: MsgAction, cx: &Context<Self>) -> AnyElement {
        let view = spec.as_ref().map(|s| self.media_touch(s, mc)).unwrap_or_default();
        let id = spec.as_ref().map(|s| s.key.1 ^ s.key.0 .0).unwrap_or(0);
        let frame = view.frame.or(poster);
        let mut d = div()
            .id(("gifv", id))
            .relative()
            .w(px(dw))
            .h(px(dh))
            .mt(px(4.))
            .rounded(px(8.))
            .overflow_hidden()
            .bg(p.embed_bg)
            .cursor_pointer()
            .when_some(frame, |d, f| d.child(img(f).size_full().object_fit(ObjectFit::Cover)))
            .child(div().absolute().top(px(6.)).left(px(6.)).px(px(4.)).rounded(px(3.)).bg(black(0.6)).text_color(gpui::white()).text_size(px(10.)).font_weight(FontWeight::BOLD).child("GIF"));
        match spec {
            Some(s) if mc.available => {
                d = d.child(self.media_marker(s.key)).on_click(self.act_fn(MediaAct::Theater(s, aspect), cx));
            }
            _ => d = d.on_click(self.on_msg(fallback, cx)),
        }
        d.into_any_element()
    }

    /// Video attachment / embed video: poster + play; inline playback with
    /// controls once started. `fallback`: what a click does when inline
    /// playback isn't possible (open in mpv / browser).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn video_box(&self, mc: &MediaCtx, p: &Pal, spec: Option<Spec>, poster: Option<Arc<RenderImage>>, dw: f32, dh: f32, aspect: (u32, u32), fallback: (MsgAction, SharedString), cx: &Context<Self>) -> AnyElement {
        let view = spec.as_ref().map(|s| self.media_touch(s, mc)).unwrap_or_default();
        let id = spec.as_ref().map(|s| s.key.1 ^ s.key.0 .0).unwrap_or(0);
        let group: SharedString = format!("vid{id}").into();
        let st = view.state.clone().unwrap_or_default();
        let started = view.active;
        let in_theater = spec.as_ref().is_some_and(|s| self.media.borrow().theater == Some(s.key));
        let frame = if in_theater { poster.clone() } else { view.frame.clone().or(poster) };
        let loading = started && (st.frames == 0 || st.buffering) && view.error.is_none();
        let mut d = div()
            .id(("video", id))
            .group(group.clone())
            .relative()
            .w(px(dw))
            .h(px(dh))
            .mt(px(4.))
            .rounded(px(8.))
            .overflow_hidden()
            .bg(gpui::black())
            .cursor_pointer()
            .when_some(frame, |d, f| d.child(img(f).size_full().object_fit(ObjectFit::Contain)));
        let play_badge = |size: f32| {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().size(px(size)).rounded_full().bg(black(0.6)).flex().items_center().justify_center().child(icons::icon(icons::PLAY, size / 2., gpui::white())))
        };
        let Some(spec) = spec.filter(|_| mc.available) else {
            return d.child(play_badge(52.)).tooltip(tooltip(fallback.1)).on_click(self.on_msg(fallback.0, cx)).into_any_element();
        };
        d = d.child(self.media_marker(spec.key));
        if let Some(e) = &view.error {
            let e: SharedString = format!("Can't play inline: {e}").into();
            return d
                .child(div().absolute().bottom_0().left_0().right_0().px(px(8.)).py(px(4.)).bg(black(0.7)).text_size(px(12.)).text_color(p.danger).child(e))
                .child(play_badge(52.))
                .tooltip(tooltip(fallback.1))
                .on_click(self.on_msg(fallback.0, cx))
                .into_any_element();
        }
        if in_theater {
            return d.child(div().absolute().inset_0().flex().items_center().justify_center().bg(black(0.5)).text_color(gpui::white()).text_size(px(13.)).child("Playing in fullscreen")).into_any_element();
        }
        if !started {
            return d.child(play_badge(52.)).on_click(self.act_fn(MediaAct::Start(spec), cx)).into_any_element();
        }
        let show_always = st.paused || st.eof;
        let ext_wait = loading && st.frames == 0 && spec.src.external_page().is_some();
        d.when(loading, |d| d.child(div().absolute().inset_0().flex().flex_col().gap(px(8.)).items_center().justify_center().child(spinner(36., white(0.9))).when(ext_wait, |d| {
            d.child(div().px(px(8.)).py(px(2.)).rounded(px(4.)).bg(black(0.6)).text_size(px(12.)).text_color(white(0.9)).child("Starting\u{2026} YouTube holds new players for a few seconds"))
        })))
            .when(st.eof, |d| d.child(play_badge(52.)))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .when(!show_always, |d| d.invisible().group_hover(group, |s| s.visible()))
                    .child(self.controls(&spec, &st, aspect, false, cx)),
            )
            .on_click(self.act_fn(MediaAct::Toggle(spec), cx))
            .into_any_element()
    }

    /// Audio attachment: file card with an inline player.
    pub(crate) fn audio_card(&self, mc: &MediaCtx, p: &Pal, msg: Id, a: &Attachment, cx: &Context<Self>) -> AnyElement {
        let url = a.url.clone();
        let spec = source(&url, Kind::Audio, mc, a.id.0, 0, 0, a.duration_secs.unwrap_or(8.)).map(|src| Spec { key: MediaKey::new(msg, &url), kind: Kind::Audio, src, size: (0, 0) });
        let view = spec.as_ref().map(|s| self.media_touch(s, mc)).unwrap_or_default();
        let st = view.state.clone().unwrap_or_default();
        let name: SharedString = a.filename.clone().into();
        let size: SharedString = crate::fmt::human_size(a.size).into();
        let dur = st.duration.or(a.duration_secs).unwrap_or(0.);
        let frac = if dur > 0. { (st.pos / dur) as f32 } else { 0. };
        let playing = view.active && !st.paused && !st.eof;
        let id = a.id.0;
        let dl = MsgAction::Download { url: a.url.clone(), filename: a.filename.clone() };
        let mut card = div()
            .id(("audio", id))
            .relative()
            .flex()
            .flex_col()
            .gap(px(10.))
            .mt(px(4.))
            .p(px(12.))
            .w(px(420.))
            .max_w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.embed_bg)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(icons::icon(icons::MUSIC, 28., p.accent))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().id("fname").overflow_hidden().whitespace_nowrap().text_ellipsis().text_color(p.link).cursor_pointer().hover(|s| s.underline()).child(name).on_click(self.on_msg(dl.clone(), cx)))
                            .child(div().text_size(px(12.)).text_color(p.text_faint).child(size)),
                    )
                    .child(icon_button("dl", icons::DOWNLOAD, 20., p.text_muted, p.hover, "Download to ~/Downloads", self.on_msg(dl, cx))),
            );
        let Some(spec) = spec.filter(|_| mc.available) else {
            return card
                .child(div().flex().flex_row().items_center().gap(px(8.)).child(icon_button("play", icons::PLAY, 20., p.text_muted, p.hover, "Play (mpv)", self.on_msg(MsgAction::Media(url), cx))))
                .into_any_element();
        };
        let key = spec.key;
        let time: SharedString = format!("{} / {}", fmt_time(st.pos), fmt_time(dur)).into();
        let vol = if st.muted { 0. } else { (if view.active { st.volume } else { self.media.borrow().volume }) as f32 / 100. };
        card = card.child(self.media_marker(key)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(self.round_play(("a-play", id), playing, MediaAct::Toggle(spec.clone()), p, cx))
                .child(div().flex_none().text_size(px(12.)).text_color(p.text_muted).child(time))
                .child(self.track(("a-seek", id), key, 0, frac, p.accent, p.text_faint.opacity(0.4), MediaAct::Seek, cx).flex_1())
                .child(self.media_btn(("a-mute", id), if vol == 0. { icons::VOLUME_X } else { icons::VOLUME }, 16., p.text_muted, MediaAct::Mute(key), cx))
                .child(self.track(("a-vol", id), key, 1, vol, p.text_muted, p.text_faint.opacity(0.4), |k, f| MediaAct::Volume(k, f * 100.), cx).w(px(56.)).flex_none()),
        );
        if let Some(e) = view.error {
            card = card.child(div().text_size(px(12.)).text_color(p.danger).child(SharedString::from(format!("Can't play inline: {e}"))));
        }
        card.into_any_element()
    }

    fn round_play(&self, id: impl Into<gpui::ElementId>, playing: bool, a: MediaAct, p: &Pal, cx: &Context<Self>) -> AnyElement {
        div()
            .id(id.into())
            .flex_none()
            .size(px(32.))
            .rounded_full()
            .bg(p.accent)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.opacity(0.85))
            .child(icons::icon(if playing { icons::PAUSE } else { icons::PLAY }, 16., p.accent_fg))
            .on_click(self.act_fn(a, cx))
            .into_any_element()
    }

    /// Voice message: play · waveform (click to seek) · time · speed.
    pub(crate) fn voice_message(&self, mc: &MediaCtx, p: &Pal, msg: Id, a: &Attachment, cx: &Context<Self>) -> AnyElement {
        let url = a.url.clone();
        let secs = a.duration_secs.unwrap_or(0.);
        let spec = source(&url, Kind::Audio, mc, a.id.0, 0, 0, secs.max(1.)).map(|src| Spec { key: MediaKey::new(msg, &url), kind: Kind::Audio, src, size: (0, 0) });
        let view = spec.as_ref().map(|s| self.media_touch(s, mc)).unwrap_or_default();
        let st = view.state.clone().unwrap_or_default();
        let dur = st.duration.filter(|d| *d > 0.).unwrap_or(secs);
        let frac = if dur > 0. && view.active { (st.pos / dur).clamp(0., 1.) as f32 } else { 0. };
        let playing = view.active && !st.paused && !st.eof;
        let wave = a.waveform.as_deref().map(decode_waveform).unwrap_or_default();
        const N: usize = 40;
        let id = a.id.0;
        let mut bars_el = div().flex().flex_row().items_center().gap(px(2.)).h(px(28.)).flex_1().min_w_0();
        for (i, v) in bars(&wave, N).into_iter().enumerate() {
            let played = (i as f32 + 0.5) / N as f32 <= frac;
            bars_el = bars_el.child(div().w(px(3.)).flex_none().h(px((v * 26.).max(3.))).rounded_full().bg(if played { p.accent } else { p.text_faint.opacity(0.6) }));
        }
        let left = if view.active && dur > 0. { (dur - st.pos).max(0.) } else { dur };
        let speed: SharedString = format!("{}×", st.speed.max(1.0)).replace(".0×", "×").into();
        let mut pill = div()
            .id(("voice", id))
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .mt(px(4.))
            .pl(px(6.))
            .pr(px(10.))
            .py(px(6.))
            .w(px(340.))
            .max_w_full()
            .rounded_full()
            .border_1()
            .border_color(p.border)
            .bg(p.embed_bg);
        match spec.filter(|_| mc.available) {
            Some(spec) => {
                let key = spec.key;
                let rects = self.media_rects.clone();
                let r1 = rects.clone();
                pill = pill
                    .child(self.media_marker(key))
                    .child(self.round_play(("v-play", id), playing, MediaAct::Toggle(spec.clone()), p, cx))
                    .child(
                        div()
                            .id(("v-wave", id))
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .child(bars_el)
                            .child(canvas(move |b, _, _| {
                                rects.borrow_mut().insert((key, 2), b);
                            }, |_, _, _, _| {})
                            .absolute()
                            .inset_0())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                                    let f = r1.borrow().get(&(key, 2)).map(|b| ((ev.position.x - b.origin.x) / b.size.width.max(px(1.))).clamp(0., 1.) as f64);
                                    if let Some(f) = f {
                                        if !this.media.borrow().is_active(&key) {
                                            this.media_act(MediaAct::Start(spec.clone()), window, cx);
                                        }
                                        this.media_act(MediaAct::Seek(key, f), window, cx);
                                    }
                                }),
                            ),
                    )
                    .child(div().flex_none().text_size(px(12.)).text_color(p.text_muted).child(SharedString::from(fmt_time(left))))
                    .child(
                        div()
                            .id(("v-speed", id))
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(p.input)
                            .text_size(px(11.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.text_muted)
                            .cursor_pointer()
                            .hover(|s| s.text_color(p.text))
                            .child(speed)
                            .tooltip(tooltip("Playback speed"))
                            .on_click(self.act_fn(MediaAct::Speed(key), cx)),
                    );
            }
            None => {
                pill = pill
                    .child(icon_button("v-ext", icons::PLAY, 18., p.text_muted, p.hover, "Play (mpv)", self.on_msg(MsgAction::Media(url), cx)))
                    .child(bars_el)
                    .child(div().text_size(px(12.)).text_color(p.text_muted).child(SharedString::from(fmt_time(secs))));
            }
        }
        pill.into_any_element()
    }

    /// The fullscreen theater over the whole window (deferred + anchored at
    /// the window origin).
    pub(crate) fn theater_overlay(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (spec0, aspect) = self.theater.clone()?;
        let vp = window.viewport_size();
        let scale = window.scale_factor();
        let (aw, ah) = (aspect.0.max(1) as f32, aspect.1.max(1) as f32);
        let (maxw, maxh) = ((f32::from(vp.width) - 96.).max(64.), (f32::from(vp.height) - 140.).max(64.));
        let s = (maxw / aw).min(maxh / ah);
        let (dw, dh) = ((aw * s).floor(), (ah * s).floor());
        // Render at display size but never above the source (the GPU scales up).
        let st0 = self.media.borrow().state(&spec0.key).unwrap_or_default();
        let (sw, _) = if st0.video_size.0 > 0 { st0.video_size } else { aspect };
        let rw = ((dw * scale) as u32).min(sw.max(2));
        let rh = ((rw as f32) * ah / aw).round() as u32;
        let spec = Spec { size: (rw.max(2), rh.max(2)), ..spec0.clone() };
        let view = self.media.borrow_mut().touch(&spec, true, true);
        let st = view.state.clone().unwrap_or_default();
        let is_gifv = spec.kind == Kind::Gifv;
        let content = div()
            .id("theater-video")
            .relative()
            .w(px(dw))
            .h(px(dh))
            .bg(gpui::black())
            .when_some(view.frame, |d, f| d.child(img(f).size_full().object_fit(ObjectFit::Contain)))
            .when(st.frames == 0 && view.error.is_none(), |d| d.child(div().absolute().inset_0().flex().items_center().justify_center().child(spinner(44., white(0.9)))))
            .when(!is_gifv, |d| d.on_click(self.act_fn(MediaAct::Toggle(spec.clone()), cx)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let mut col = div().flex().flex_col().gap(px(8.)).child(content);
        if !is_gifv {
            col = col.child(div().w(px(dw)).rounded(px(6.)).overflow_hidden().child(self.controls(&spec, &st, aspect, true, cx)));
        }
        let el = div()
            .id("theater")
            .occlude()
            .track_focus(&self.theater_focus)
            .w(vp.width)
            .h(vp.height)
            .bg(black(0.92))
            .flex()
            .items_center()
            .justify_center()
            .child(col)
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .right(px(16.))
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .when(!is_gifv, |d| {
                        d.child(
                            div()
                                .id("theater-os-full")
                                .size(px(36.))
                                .rounded_full()
                                .bg(white(0.12))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|s| s.bg(white(0.2)))
                                .child(icons::icon(MAXIMIZE, 18., gpui::white()))
                                .tooltip(tooltip("Fullscreen (F)"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_os_fullscreen(window);
                                })),
                        )
                    })
                    .child(
                        div()
                            .id("theater-close")
                            .size(px(36.))
                            .rounded_full()
                            .bg(white(0.12))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(white(0.2)))
                            .child(icons::icon(icons::X, 18., gpui::white()))
                            .tooltip(tooltip("Close (Esc)"))
                            .on_click(self.act_fn(MediaAct::CloseTheater, cx)),
                    ),
            )
            .on_click(self.act_fn(MediaAct::CloseTheater, cx))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "escape" => this.media_act(MediaAct::CloseTheater, window, cx),
                "space" if !is_gifv => this.media_act(MediaAct::Toggle(spec.clone()), window, cx),
                "f" if !is_gifv => this.toggle_os_fullscreen(window),
                _ => {}
            }));
        let painted = self.media.borrow().painted_set();
        let key = spec0.key;
        let el = el.child(canvas(|_, _, _| {}, move |_, _, _, _| {
            painted.borrow_mut().insert(key);
        }).absolute().size(px(1.)));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(el)).with_priority(20).into_any_element())
    }

    fn toggle_os_fullscreen(&mut self, window: &mut Window) {
        self.made_fullscreen = !window.is_fullscreen();
        window.toggle_fullscreen();
    }

    /// Context-menu helper: a message's media URLs for "Open in mpv".
    pub(crate) fn media_urls(m: &corvid_discord::model::Message, images: &Images) -> Vec<String> {
        let _ = images;
        let mut v: Vec<String> = m.attachments.iter().filter(|a| a.is_video() || a.is_audio() || a.filename.to_lowercase().ends_with(".gif")).map(|a| a.url.clone()).collect();
        for e in &m.embeds {
            if let Some(u) = e.video.as_ref().and_then(|v| v.proxy_url.clone()).filter(|u| crate::images::allowed(u)) {
                v.push(u);
            }
        }
        v
    }
}
