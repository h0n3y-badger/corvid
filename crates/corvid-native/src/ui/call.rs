//! Call view (main area while in voice): a grid of participant tiles
//! (avatar with speaking ring, or live camera video), Go Live stream tiles
//! with "Watch stream", a focused (large) tile mode, and the control bar
//! (mute, deafen, camera, share screen, fullscreen, disconnect).
//!
//! Video comes from the session's `FrameBoard` (decoder threads write the
//! newest BGRA frame per video); a task wakes the view when frames arrive,
//! capped at ~60 redraws a second. Each frame becomes a `RenderImage`; the
//! previous one is dropped from the sprite atlas right away.
// SPDX-License-Identifier: MIT

use crate::icons;
use crate::session::{Changes, Session, VoiceStatus};
use crate::theme::{pal, Pal};
use crate::ui::widgets::{avatar, tooltip};
use corvid_discord::model::Id;
use corvid_voice::VideoKey;
use gpui::{div, img, prelude::*, pulsating_between, px, Animation, AnimationExt as _, AnyElement, Context, Entity, FontWeight, Hsla, ObjectFit, RenderImage, SharedString, Task, Window};
use smallvec::SmallVec;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const MAXIMIZE: &str = "icons/maximize.svg";
const MINIMIZE: &str = "icons/minimize.svg";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tile {
    User(Id),
    Stream(Id),
    /// A DM / group DM recipient who isn't in the call (rung or not).
    Away(Id),
}

pub struct CallView {
    session: Entity<Session>,
    frames: HashMap<VideoKey, (u64, Arc<RenderImage>)>,
    /// Images replaced since the last paint; dropped from the atlas on the
    /// next render (after the frame that showed them).
    retired: Vec<Arc<RenderImage>>,
    _wake: Task<()>,
    /// Redraws once a second for the call timer while the view is open.
    tick: Option<(Task<()>, Rc<Cell<bool>>)>,
    _sub: gpui::Subscription,
}

impl CallView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let waker = session.read(cx).call.board.waker();
        let wake = cx.spawn(async move |this, cx| {
            while waker.recv().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(16)).await;
            }
        });
        let sub = cx.subscribe(&session, |_, _, ch: &Changes, cx| {
            if ch.voice || ch.all || ch.presence {
                cx.notify();
            }
        });
        CallView { session, frames: HashMap::new(), retired: vec![], _wake: wake, tick: None, _sub: sub }
    }

    /// A once-a-second redraw for the call timer while the view is shown
    /// (it stops by itself when the view closes; render restarts it).
    fn ensure_tick(&mut self, in_call: bool, cx: &mut Context<Self>) {
        if !in_call {
            self.tick = None;
            return;
        }
        if self.tick.as_ref().is_some_and(|(_, alive)| alive.get()) {
            return;
        }
        let alive = Rc::new(Cell::new(true));
        let a2 = alive.clone();
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let open = this.update(cx, |v, cx| {
                    let open = v.session.read(cx).call.open;
                    if open {
                        cx.notify();
                    }
                    open
                });
                if !matches!(open, Ok(true)) {
                    break;
                }
            }
            a2.set(false);
        });
        self.tick = Some((task, alive));
    }

    /// Current frame for `key` as a RenderImage (cached by serial).
    fn frame(&mut self, key: VideoKey, board: &corvid_voice::FrameBoard) -> Option<Arc<RenderImage>> {
        let Some(f) = board.get(key) else {
            if let Some((_, old)) = self.frames.remove(&key) {
                self.retired.push(old);
            }
            return None;
        };
        if let Some((serial, img)) = self.frames.get(&key)
            && *serial == f.serial
        {
            return Some(img.clone());
        }
        let buf = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(f.width, f.height, f.bgra.as_ref().clone())?;
        let img = Arc::new(RenderImage::new(SmallVec::from_elem(image::Frame::new(buf), 1)));
        if let Some((_, old)) = self.frames.insert(key, (f.serial, img.clone())) {
            self.retired.push(old);
        }
        Some(img)
    }

    fn tiles(&self, cx: &Context<Self>) -> Vec<Tile> {
        let session = self.session.read(cx);
        let Some(ch) = session.voice.channel else { return vec![] };
        let s = session.store();
        let me = s.me.id;
        let mut members: Vec<_> = s.voice_members(ch).into_iter().cloned().collect();
        members.sort_by_key(|v| (v.user_id != me, s.display_name(v.guild_id, v.user_id).to_lowercase()));
        let mut users: Vec<Id> = members.iter().map(|v| v.user_id).collect();
        if !users.contains(&me) {
            users.insert(0, me);
        }
        let mut tiles = vec![];
        // Streams first (they are what people look at), then people.
        let sharing = session.call.sharing(me).is_some();
        for u in &users {
            let live = members.iter().any(|v| v.user_id == *u && v.self_stream == Some(true));
            if live || (*u == me && sharing) || session.call.watching(*u) {
                tiles.push(Tile::Stream(*u));
            }
        }
        tiles.extend(users.iter().copied().map(Tile::User));
        // DM calls: the recipients who aren't here (being rung, or not).
        if let Some(c) = s.channels.get(&ch).filter(|c| c.kind.is_private()) {
            tiles.extend(c.recipient_ids.iter().copied().filter(|u| !users.contains(u)).map(Tile::Away));
        }
        tiles
    }

    fn key_of(&self, t: Tile, me: Id) -> VideoKey {
        match t {
            Tile::User(u) if u == me => VideoKey::LocalCamera,
            Tile::User(u) => VideoKey::Camera(u.0),
            Tile::Stream(u) if u == me => VideoKey::LocalScreen,
            Tile::Stream(u) => VideoKey::Stream(u.0),
            Tile::Away(u) => VideoKey::Camera(u.0),
        }
    }

    fn tile(&mut self, t: Tile, w: f32, h: f32, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        if let Tile::Away(u) = t {
            return self.away_tile(u, w, h, cx);
        }
        let p = pal(cx);
        let session = self.session.read(cx);
        let board = session.call.board.clone();
        let s = session.store();
        let me = s.me.id;
        let guild = session.voice.guild;
        let (uid, is_stream) = match t {
            Tile::User(u) => (u, false),
            Tile::Stream(u) => (u, true),
            Tile::Away(u) => (u, false),
        };
        let user = s.users.get(&uid).cloned().unwrap_or_default();
        let name = s.display_name(guild, uid);
        let vs = session.voice.channel.and_then(|c| s.voice_members(c).into_iter().find(|v| v.user_id == uid).cloned());
        drop(s);
        let speaking = !is_stream && (session.voice.speaking.contains(&uid) || uid == me && session.voice.self_speaking);
        let muted = vs.as_ref().is_some_and(|v| v.self_mute || v.mute) || uid == me && session.voice.mute;
        let watching = is_stream && (uid == me || session.call.watching(uid));
        let key = self.key_of(t, me);
        let images = session.images.read(cx);
        let small = h < 130.;
        let av_size = if small { (h * 0.32).max(24.) } else { (h * 0.36).clamp(32., 96.) };
        let av = avatar(images, &p, &user, av_size, None, p.input, speaking);
        let frame = if !is_stream || watching { self.frame(key, &board) } else { None };
        let has_frame = frame.is_some();
        let weak = self.session.downgrade();
        let label: SharedString = if is_stream { format!("{name} (screen)").into() } else { name.into() };

        let mut body = div().relative().flex().items_center().justify_center().when(!has_frame, |d| d.pb(px(if small { 22. } else { 34. }))).size_full().rounded(px(8.)).overflow_hidden().bg(p.rail);
        body = match frame {
            Some(img_) => body.child(img(img_).size_full().object_fit(ObjectFit::Contain)),
            None if is_stream && !watching => body.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .child(av)
                    .child(
                        div()
                            .id(("watch", uid.0))
                            .px(px(14.))
                            .py(px(6.))
                            .rounded(px(4.))
                            .bg(p.accent)
                            .text_color(p.accent_fg)
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .child("Watch stream")
                            .on_click({
                                let w = weak.clone();
                                move |_, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(s) = w.upgrade() {
                                        s.update(cx, |s, cx| s.watch_stream(uid, cx));
                                    }
                                }
                            }),
                    ),
            ),
            None if is_stream => body.child(div().text_color(p.text_muted).text_size(px(14.)).child("Connecting to stream…")),
            None => body.child(div().rounded_full().border_4().border_color(if speaking { p.speaking } else { gpui::transparent_black() }).child(av)),
        };
        // Name plate + badges.
        body = body.child(
            div()
                .absolute()
                .left(px(8.))
                .bottom(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(8.))
                .py(px(3.))
                .rounded(px(4.))
                .bg(gpui::black().opacity(0.55))
                .when(is_stream, |d| d.child(live_badge(&p)))
                .when(muted && !is_stream, |d| d.child(icons::icon(icons::MIC_OFF, 14., p.danger)))
                .child(div().text_size(px(13.)).text_color(gpui::white()).max_w(px((w - 80.).max(40.))).overflow_hidden().whitespace_nowrap().text_ellipsis().child(label)),
        );
        if is_stream && watching && uid != me {
            body = body.child(
                div()
                    .id(("stopwatch", uid.0))
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .bg(gpui::black().opacity(0.55))
                    .text_size(px(12.))
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .child("Stop watching")
                    .on_click({
                        let w = weak.clone();
                        move |_, _, cx| {
                            cx.stop_propagation();
                            if let Some(s) = w.upgrade() {
                                s.update(cx, |s, cx| s.stop_watching(uid, cx));
                            }
                        }
                    }),
            );
        }
        let ring: Hsla = if speaking { p.speaking } else { gpui::transparent_black() };
        div()
            .id(SharedString::from(format!("tile-{}-{}", if is_stream { "s" } else { "u" }, uid.0)))
            .w(px(w))
            .h(px(h))
            .flex_none()
            .rounded(px(10.))
            .border_2()
            .border_color(ring)
            .cursor_pointer()
            .child(body)
            .on_click(move |_, _, cx| {
                if let Some(s) = weak.upgrade() {
                    s.update(cx, |s, cx| s.set_call_focus(if focused { None } else { Some(key) }, cx));
                }
            })
            .into_any_element()
    }

    /// A DM recipient not in the call: greyed avatar, "Ringing…" while
    /// Discord rings them, else a Ring button.
    fn away_tile(&mut self, uid: Id, w: f32, h: f32, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let Some(ch) = session.voice.channel else { return div().into_any_element() };
        let s = session.store();
        let user = s.users.get(&uid).cloned().unwrap_or_default();
        let name: SharedString = s.display_name(None, uid).into();
        let ringing = s.calls.get(&ch).is_some_and(|c| c.is_ringing(uid));
        drop(s);
        let images = session.images.read(cx);
        let small = h < 130.;
        let av_size = if small { (h * 0.32).max(24.) } else { (h * 0.36).clamp(32., 96.) };
        let av = avatar(images, &p, &user, av_size, None, p.input, false);
        let weak = self.session.downgrade();
        let ring_el: AnyElement = if ringing {
            // The avatar's ring pulses while the phone rings.
            div()
                .rounded_full()
                .border_4()
                .border_color(p.success)
                .child(av)
                .with_animation(("ringing", uid.0), Animation::new(Duration::from_millis(1400)).repeat().with_easing(pulsating_between(0.35, 1.0)), |d, t| d.opacity(t))
                .into_any_element()
        } else {
            div().rounded_full().border_4().border_color(gpui::transparent_black()).opacity(0.45).child(av).into_any_element()
        };
        let action: AnyElement = if ringing {
            div()
                .debug_selector(|| format!("call-ringing-{uid}"))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .text_size(px(13.))
                .text_color(p.text_muted)
                .child(icons::icon(icons::BELL, 14., p.text_muted))
                .child("Ringing…")
                .into_any_element()
        } else {
            div()
                .id(("ring", uid.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(14.))
                .py(px(5.))
                .rounded(px(4.))
                .bg(p.success)
                .text_color(p.badge_fg)
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .child(icons::icon(icons::PHONE, 14., p.badge_fg))
                .child("Ring")
                .tooltip(tooltip("Ring them again"))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if let Some(s) = weak.upgrade() {
                        s.update(cx, |s, cx| s.ring_again(ch, Some(vec![uid]), cx));
                    }
                })
                .into_any_element()
        };
        let body = div()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(if small { 4. } else { 10. }))
            .pb(px(if small { 22. } else { 34. }))
            .size_full()
            .rounded(px(8.))
            .overflow_hidden()
            .bg(p.rail)
            .child(ring_el)
            .child(action)
            .child(
                div()
                    .absolute()
                    .left(px(8.))
                    .bottom(px(8.))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .bg(gpui::black().opacity(0.55))
                    .child(div().text_size(px(13.)).text_color(gpui::white().opacity(0.75)).max_w(px((w - 80.).max(40.))).overflow_hidden().whitespace_nowrap().text_ellipsis().child(name)),
            );
        div()
            .id(SharedString::from(format!("tile-a-{}", uid.0)))
            .w(px(w))
            .h(px(h))
            .flex_none()
            .rounded(px(10.))
            .border_2()
            .border_color(gpui::transparent_black())
            .child(body)
            .into_any_element()
    }

    fn controls(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let session = self.session.read(cx);
        let me = session.store().me.id;
        let (mute, deaf, camera) = (session.voice.mute, session.voice.deaf, session.voice.camera);
        let sharing = session.call.sharing(me).is_some();
        let picking = session.call.picking;
        let stream_audio_off = session.call.stream_audio_off;
        let fullscreen = window.is_fullscreen();
        let w = self.session.downgrade();
        let btn = |id: &'static str, icon: &'static str, on: bool, danger: bool, tip: &'static str, f: fn(&mut Session, &mut Context<Session>)| {
            let w = w.clone();
            let bg = if danger { p.danger } else if on { p.text } else { p.input };
            let fg = if danger { p.badge_fg } else if on { p.chat } else { p.text };
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(px(48.))
                .rounded_full()
                .bg(bg)
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .child(icons::icon(icon, 22., fg))
                .tooltip(tooltip(tip))
                .on_click(move |_, _, cx| {
                    if let Some(s) = w.upgrade() {
                        s.update(cx, |s, cx| f(s, cx));
                    }
                })
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .py(px(14.))
            .child(btn("call-mute", if mute { icons::MIC_OFF } else { icons::MIC }, mute, false, if mute { "Unmute" } else { "Mute" }, |s, cx| s.toggle_mute(cx)))
            .child(btn("call-deaf", if deaf { icons::HEADPHONES_OFF } else { icons::HEADPHONES }, deaf, false, if deaf { "Undeafen" } else { "Deafen" }, |s, cx| s.toggle_deaf(cx)))
            .child(btn("call-camera", icons::VIDEO, camera, false, if camera { "Turn off camera" } else { "Turn on camera" }, |s, cx| s.toggle_camera(cx)))
            .child(btn(
                "call-share",
                icons::SCREEN_SHARE,
                sharing || picking,
                false,
                if sharing { "Stop sharing" } else if picking { "Choose what to share…" } else { "Share your screen" },
                |s, cx| {
                    let me = s.me();
                    if s.call.sharing(me).is_some() {
                        s.stop_share(cx)
                    } else {
                        s.start_share(cx)
                    }
                },
            ))
            .when(sharing, |d| {
                d.child(btn(
                    "call-stream-audio",
                    if stream_audio_off { icons::VOLUME_X } else { icons::VOLUME },
                    false,
                    false,
                    if stream_audio_off { "Share stream audio" } else { "Stop sharing stream audio" },
                    |s, cx| s.toggle_stream_audio(cx),
                ))
            })
            .child(
                div()
                    .id("call-fullscreen")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(48.))
                    .rounded_full()
                    .bg(p.input)
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.85))
                    .child(icons::icon(if fullscreen { MINIMIZE } else { MAXIMIZE }, 22., p.text))
                    .tooltip(tooltip(if fullscreen { "Exit full screen" } else { "Full screen" }))
                    .on_click(|_, window, _| window.toggle_fullscreen()),
            )
            .child(btn("call-chat", icons::MESSAGE_CIRCLE, false, false, "Open Chat", |s, cx| {
                if let Some(c) = s.voice.channel {
                    s.open_chat(c, cx)
                }
            }))
            .child(btn("call-leave", icons::PHONE_OFF, false, true, "Disconnect", |s, cx| s.leave_voice(cx)))
            .into_any_element()
    }
}

fn live_badge(p: &Pal) -> AnyElement {
    div().px(px(4.)).rounded(px(3.)).bg(p.danger).text_size(px(10.)).font_weight(FontWeight::BOLD).text_color(p.badge_fg).child("LIVE").into_any_element()
}

impl Render for CallView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for old in self.retired.drain(..) {
            cx.drop_image(old, Some(window));
        }
        let p = pal(cx);
        let session = self.session.read(cx);
        let me = session.store().me.id;
        let channel = session.voice.channel;
        let title: SharedString = channel.map(|c| session.store().channel_name(c)).unwrap_or_default().into();
        let status = match &session.voice.status {
            VoiceStatus::Connected => None,
            VoiceStatus::Connecting => Some("Connecting…".to_owned()),
            VoiceStatus::Failed(why) => Some(format!("Connection failed: {why}")),
            VoiceStatus::Idle => Some("Disconnected".to_owned()),
        };
        let focus = session.call.focus;
        let weak = self.session.downgrade();
        // DM / group DM calls: their start time (the call message), and
        // recipients who aren't here yet nor being rung.
        let (dm, started, ring_all) = {
            let s = session.store();
            let ch = channel.and_then(|c| s.channels.get(&c));
            let dm = ch.is_some_and(|c| c.kind.is_private());
            let call = channel.and_then(|c| s.calls.get(&c));
            let started = call.and_then(|c| c.started_ms()).filter(|_| dm).or(session.voice.joined_ms);
            let inside: Vec<Id> = channel.map(|c| s.voice_members(c).iter().map(|v| v.user_id).collect()).unwrap_or_default();
            let ring_all = dm && ch.is_some_and(|c| c.recipient_ids.iter().any(|u| !inside.contains(u) && !call.is_some_and(|k| k.is_ringing(*u))));
            (dm, started, ring_all)
        };
        let elapsed: Option<SharedString> = started.map(|t| crate::fmt::call_duration(crate::fmt::now_ms() - t as i64).into());
        self.ensure_tick(channel.is_some(), cx);
        let weak_ring = self.session.downgrade();
        let tiles = self.tiles(cx);
        let size = window.viewport_size();
        // Main area width: window minus rail (72) and sidebar (240).
        let area_w = (f32::from(size.width) - 312.).max(320.);
        let area_h = (f32::from(size.height) - 48. - 76.).max(200.);

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .h(px(48.))
            .px(px(16.))
            .border_b_1()
            .border_color(p.divider)
            .child(if dm { icons::icon(icons::PHONE, 20., p.success) } else { icons::icon(icons::VOLUME, 20., p.text_muted) })
            .child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).child(title))
            .children(elapsed.map(|e| div().debug_selector(|| "call-elapsed".into()).text_size(px(13.)).text_color(p.text_muted).child(e)))
            .children(status.map(|s| div().text_size(px(13.)).text_color(p.warning).child(s)))
            .child(div().flex_1())
            .when(ring_all, |d| {
                d.child(
                    div()
                        .id("call-ring-all")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .text_size(px(13.))
                        .text_color(p.text_muted)
                        .child(icons::icon(icons::BELL, 16., p.text_muted))
                        .child("Ring again")
                        .tooltip(tooltip("Ring everyone who isn't here"))
                        .on_click(move |_, _, cx| {
                            if let Some(s) = weak_ring.upgrade() {
                                s.update(cx, |s, cx| {
                                    if let Some(c) = s.voice.channel {
                                        s.ring_again(c, None, cx);
                                    }
                                });
                            }
                        }),
                )
            })
            .child(
                div()
                    .id("call-to-chat")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .text_size(px(13.))
                    .text_color(p.text_muted)
                    .child(icons::icon(icons::MESSAGE, 16., p.text_muted))
                    .child("Back to chat")
                    .on_click(move |_, _, cx| {
                        if let Some(s) = weak.upgrade() {
                            s.update(cx, |s, cx| s.show_call(false, cx));
                        }
                    }),
            );

        let focused = focus.and_then(|k| tiles.iter().copied().find(|t| self.key_of(*t, me) == k));
        let stage: AnyElement = match focused {
            Some(ft) => {
                let strip_h = 112.;
                let big_h = (area_h - strip_h - 24.).max(160.);
                let big_w = (big_h * 16. / 9.).min(area_w - 32.);
                let big = self.tile(ft, big_w, big_w * 9. / 16., true, cx);
                let mut strip = div().flex().flex_row().gap(px(8.)).justify_center();
                for t in tiles.into_iter().filter(|t| *t != ft) {
                    strip = strip.child(self.tile(t, 176., 99., false, cx));
                }
                div().flex().flex_col().items_center().justify_center().gap(px(12.)).size_full().child(big).child(strip).into_any_element()
            }
            None => {
                let n = tiles.len().max(1);
                let cols = match n {
                    1 => 1,
                    2..=4 => 2,
                    5..=9 => 3,
                    _ => 4,
                };
                let rows = n.div_ceil(cols);
                let gap = 12.;
                let w_by_cols = (area_w - 32. - gap * (cols as f32 - 1.)) / cols as f32;
                let w_by_rows = ((area_h - 24. - gap * (rows as f32 - 1.)) / rows as f32) * 16. / 9.;
                let w = w_by_cols.min(w_by_rows).clamp(160., 960.);
                let mut grid = div().flex().flex_row().flex_wrap().justify_center().content_center().gap(px(gap)).max_w(px(w * cols as f32 + gap * cols as f32));
                for t in tiles {
                    grid = grid.child(self.tile(t, w, w * 9. / 16., false, cx));
                }
                div().flex().items_center().justify_center().size_full().child(grid).into_any_element()
            }
        };
        let controls = self.controls(window, cx);
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.chat)
            .text_color(p.text)
            .child(header)
            .child(div().flex_1().min_h_0().p(px(16.)).child(stage))
            .child(controls)
    }
}
