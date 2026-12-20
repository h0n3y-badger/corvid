//! Voice & Audio settings: mic test (live level meter with the voice
//! activity threshold as a draggable marker, "Let's Check" loopback of the
//! processed mic), output test sound, camera preview, screen share options.
// SPDX-License-Identifier: MIT

use super::SettingsView;
use crate::settings::UiSettings;
use crate::theme::pal;
use corvid_voice::mictest::{MicTest, MicTestEvent, MicTestSettings};
use corvid_voice::{Capture, CameraDevice, FrameBoard, VideoKey};
use gpui::{canvas, div, img, prelude::*, px, AnyElement, Bounds, Context, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, RenderImage, SharedString, Task};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use smallvec::SmallVec;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DB_MIN: f32 = -100.;

struct Mic {
    test: MicTest,
    _task: Task<()>,
}

struct Preview {
    _capture: Capture,
    board: Arc<FrameBoard>,
    stop: Arc<AtomicBool>,
    image: Option<(u64, Arc<RenderImage>)>,
    _task: Task<()>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct VoiceTest {
    mic: Option<Mic>,
    level_db: f32,
    open: bool,
    error: Option<SharedString>,
    meter: Rc<Cell<Option<Bounds<Pixels>>>>,
    dragging: bool,
    cameras: Option<Vec<CameraDevice>>,
    cameras_loading: bool,
    preview: Option<Preview>,
    preview_starting: bool,
    tone_playing: bool,
    /// Screenshots: show the meter as if a test were running.
    #[cfg(test)]
    fake: bool,
}

fn mic_settings(st: &UiSettings) -> MicTestSettings {
    MicTestSettings {
        input_device: st.voice.input_device.clone(),
        output_device: st.voice.output_device.clone(),
        input_gain: st.voice.input_gain,
        noise_suppression: st.voice.noise_suppression,
        vad_threshold_db: st.voice.vad_threshold_db,
        loopback: true,
        output_volume: st.voice.output_volume,
    }
}

/// Fraction 0..1 of the meter for a dB value.
pub fn db_frac(db: f32) -> f32 {
    ((db - DB_MIN) / -DB_MIN).clamp(0., 1.)
}

impl SettingsView {
    fn toggle_mic_test(&mut self, cx: &mut Context<Self>) {
        if self.voice_test.mic.take().is_some() {
            self.voice_test.level_db = DB_MIN;
            self.voice_test.open = false;
            cx.notify();
            return;
        }
        self.voice_test.error = None;
        let (test, rx) = MicTest::start(mic_settings(cx.global::<UiSettings>()));
        let task = cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let ok = this.update(cx, |this, cx| {
                    match ev {
                        MicTestEvent::Level { db, open } => {
                            this.voice_test.level_db = db;
                            this.voice_test.open = open;
                        }
                        MicTestEvent::Error(e) => this.voice_test.error = Some(e.into()),
                    }
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
        });
        self.voice_test.mic = Some(Mic { test, _task: task });
        cx.notify();
    }

    /// Threshold from a pointer x position on the meter.
    fn set_threshold_at(&mut self, x: Pixels, save: bool, cx: &mut Context<Self>) {
        let Some(b) = self.voice_test.meter.get() else { return };
        let frac = ((f32::from(x) - f32::from(b.origin.x)) / f32::from(b.size.width).max(1.)).clamp(0., 1.);
        let db = (DB_MIN + frac * -DB_MIN).round();
        if save {
            let dir = self.session.read(cx).backend.data_dir.clone();
            Self::save(cx, &dir, |s| s.voice.vad_threshold_db = db);
            self.session.read(cx).apply_voice_config(cx);
        } else {
            cx.global_mut::<UiSettings>().voice.vad_threshold_db = db;
        }
        cx.notify();
    }

    fn load_cameras(&mut self, cx: &mut Context<Self>) {
        if self.voice_test.cameras.is_some() || self.voice_test.cameras_loading {
            return;
        }
        self.voice_test.cameras_loading = true;
        cx.spawn(async move |this, cx| {
            let list = cx.background_executor().spawn(async move { corvid_voice::cameras() }).await;
            let _ = this.update(cx, |this, cx| {
                this.voice_test.cameras = Some(list);
                this.voice_test.cameras_loading = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        if self.voice_test.preview.take().is_some() {
            cx.notify();
            return;
        }
        if self.voice_test.preview_starting {
            return;
        }
        self.voice_test.preview_starting = true;
        let node = cx.global::<UiSettings>().voice.camera;
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { Capture::camera(node) }).await;
            let _ = this.update(cx, |this, cx| {
                this.voice_test.preview_starting = false;
                match res {
                    Ok(cap) => {
                        let board = FrameBoard::new();
                        let stop = Arc::new(AtomicBool::new(false));
                        let (slot, b2, s2) = (cap.slot(), board.clone(), stop.clone());
                        let _ = std::thread::Builder::new().name("corvid-cam-preview".into()).spawn(move || {
                            let mut gen_ = 0;
                            while !s2.load(Ordering::Relaxed) && !slot.is_closed() {
                                if let Some((g, f)) = slot.wait_newer(gen_, Duration::from_millis(200)) {
                                    gen_ = g;
                                    if let Some((w, h, px)) = f.to_bgra_preview(640) {
                                        b2.put(VideoKey::LocalCamera, w, h, px);
                                    }
                                }
                            }
                        });
                        let waker = board.waker();
                        let task = cx.spawn(async move |this, cx| {
                            while waker.recv().await.is_ok() {
                                if this.update(cx, |_, cx| cx.notify()).is_err() {
                                    break;
                                }
                                cx.background_executor().timer(Duration::from_millis(33)).await;
                            }
                        });
                        this.voice_test.preview = Some(Preview { _capture: cap, board, stop, image: None, _task: task });
                    }
                    Err(e) => this.voice_test.error = Some(format!("Camera: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn play_tone(&mut self, cx: &mut Context<Self>) {
        if self.voice_test.tone_playing {
            return;
        }
        self.voice_test.tone_playing = true;
        let st = cx.global::<UiSettings>().voice.clone();
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { corvid_voice::mictest::play_test_tone(st.output_device.as_deref(), st.output_volume) }).await;
            let _ = this.update(cx, |this, cx| {
                this.voice_test.tone_playing = false;
                if let Err(e) = res {
                    this.voice_test.error = Some(format!("Output: {e}").into());
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub fn show_voice_with_level(&mut self, db: f32, open: bool) {
        self.section = super::Section::Voice;
        self.voice_test.fake = true;
        self.voice_test.level_db = db;
        self.voice_test.open = open;
        self.voice_test.cameras = Some(vec![]);
    }

    pub(super) fn voice_test_section(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> AnyElement {
        let p = pal(cx);
        let st = cx.global::<UiSettings>().clone();
        // Keep a running test in step with the settings (devices, gain, NS).
        if let Some(m) = &self.voice_test.mic {
            let want = mic_settings(&st);
            if m.test.settings() != want {
                m.test.set(want);
            }
        }
        self.load_cameras(cx);
        #[cfg(test)]
        let testing = self.voice_test.mic.is_some() || self.voice_test.fake;
        #[cfg(not(test))]
        let testing = self.voice_test.mic.is_some();
        let level = if testing { db_frac(self.voice_test.level_db) } else { 0. };
        let thr = db_frac(st.voice.vad_threshold_db);
        let open = testing && self.voice_test.open;
        let meter_bounds = self.voice_test.meter.clone();
        let meter = div()
            .id("vad-meter")
            .relative()
            .h(px(28.))
            .flex_1()
            .rounded(px(4.))
            .bg(p.input)
            .cursor_pointer()
            .overflow_hidden()
            // Below the threshold (would not transmit) / above.
            .child(div().absolute().top_0().bottom_0().left_0().w(gpui::relative(thr)).bg(p.warning.opacity(0.18)))
            .child(div().absolute().top_0().bottom_0().right_0().w(gpui::relative(1. - thr)).bg(p.success.opacity(0.18)))
            .child(div().absolute().top(px(9.)).h(px(10.)).left_0().w(gpui::relative(level)).rounded(px(2.)).bg(if open { p.success } else { p.text_faint }))
            .child(div().absolute().top_0().bottom_0().left(gpui::relative(thr)).w(px(3.)).ml(px(-1.)).bg(p.text))
            .child(canvas(move |b, _, _| meter_bounds.set(Some(b)), |_, _, _, _| {}).absolute().inset_0())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.voice_test.dragging = true;
                    this.set_threshold_at(ev.position.x, false, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.voice_test.dragging && ev.dragging() {
                    this.set_threshold_at(ev.position.x, false, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| {
                    if std::mem::take(&mut this.voice_test.dragging) {
                        this.set_threshold_at(ev.position.x, true, cx);
                    }
                }),
            );
        let check_label = if testing { "Stop Testing" } else { "Let's Check" };
        let check = Button::new("mic-check").label(check_label).when(!testing, |b| b.primary()).on_click(cx.listener(|this, _, _, cx| this.toggle_mic_test(cx)));
        let tone = Button::new("test-tone").label(if self.voice_test.tone_playing { "Playing…" } else { "Play Test Sound" }).on_click(cx.listener(|this, _, _, cx| this.play_tone(cx)));

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .py(px(12.))
            .border_b_1()
            .border_color(p.divider)
            .child(div().font_weight(FontWeight::MEDIUM).child("Mic Test"))
            .child(div().text_size(px(13.)).text_color(p.text_muted).child(
                "Say something: you hear yourself through the output device as others would (after gain, noise suppression and the voice activity gate). Drag the white marker to set the input sensitivity; the bar turns green while you would be transmitting.",
            ))
            .child(div().flex().flex_row().items_center().gap(px(12.)).child(check).child(meter))
            .child(div().flex().flex_row().items_center().gap(px(12.)).child(tone).child(
                div().text_size(px(12.)).text_color(p.text_faint).child(SharedString::from(format!(
                    "Sensitivity {} dB{}",
                    st.voice.vad_threshold_db.round(),
                    if testing { format!(" · input {} dB", self.voice_test.level_db.round()) } else { String::new() }
                ))),
            ));
        if let Some(e) = &self.voice_test.error {
            col = col.child(div().text_size(px(13.)).text_color(p.danger).child(e.clone()));
        }

        // Camera.
        let cams = self.voice_test.cameras.clone();
        let mut cam = div().flex().flex_col().gap(px(8.)).py(px(12.)).border_b_1().border_color(p.divider).child(div().font_weight(FontWeight::MEDIUM).child("Camera"));
        match cams {
            None => cam = cam.child(div().text_size(px(13.)).text_color(p.text_muted).child("Looking for cameras…")),
            Some(list) if list.is_empty() => {
                cam = cam.child(div().text_size(px(13.)).text_color(p.text_muted).child("No camera found (PipeWire lists no Video/Source device). Camera video is untested on this machine."));
            }
            Some(list) => {
                let dir = self.session.read(cx).backend.data_dir.clone();
                let cur = st.voice.camera;
                let cur_label: SharedString = cur.and_then(|n| list.iter().find(|c| c.node_id == n)).or(list.first()).map(|c| c.name.clone()).unwrap_or_default().into();
                let picker = Button::new("cam-pick").label(cur_label).dropdown_menu(move |menu, _, _| {
                    let mut m = menu;
                    for c in &list {
                        let (dir, node) = (dir.clone(), c.node_id);
                        m = m.item(PopupMenuItem::new(c.name.clone()).checked(cur == Some(node)).on_click(move |_, _, cx| {
                            SettingsView::save(cx, &dir, |s| s.voice.camera = Some(node));
                        }));
                    }
                    m
                });
                let previewing = self.voice_test.preview.is_some();
                let btn = Button::new("cam-preview")
                    .label(if previewing { "Stop Preview" } else if self.voice_test.preview_starting { "Starting…" } else { "Test Video" })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_preview(cx)));
                cam = cam.child(div().flex().flex_row().gap(px(12.)).items_center().child(picker).child(btn));
                if let Some(pv) = self.voice_test.preview.as_mut()
                    && let Some(f) = pv.board.get(VideoKey::LocalCamera)
                {
                    let reuse = pv.image.as_ref().filter(|(s, _)| *s == f.serial).map(|(_, i)| i.clone());
                    let image = match reuse {
                        Some(i) => Some(i),
                        None => image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(f.width, f.height, f.bgra.as_ref().clone()).map(|buf| {
                            let i = Arc::new(RenderImage::new(SmallVec::from_elem(image::Frame::new(buf), 1)));
                            if let Some((_, old)) = pv.image.replace((f.serial, i.clone())) {
                                cx.drop_image(old, Some(window));
                            }
                            i
                        }),
                    };
                    if let Some(i) = image {
                        cam = cam.child(div().w(px(480.)).h(px(270.)).rounded(px(8.)).overflow_hidden().bg(p.rail).child(img(i).size_full().object_fit(ObjectFit::Contain)));
                    }
                }
            }
        }

        // Screen share.
        let dir = self.session.read(cx).backend.data_dir.clone();
        let fps_dir = dir.clone();
        let fps_label: SharedString = format!("{} fps", st.voice.share_fps).into();
        let res_label: SharedString = match st.voice.share_height {
            0 => "Source".into(),
            h => format!("{h}p").into(),
        };
        let (cur_fps, cur_h) = (st.voice.share_fps, st.voice.share_height);
        let share = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.))
            .py(px(12.))
            .border_b_1()
            .border_color(p.divider)
            .child(div().flex_1().min_w_0().flex().flex_col().child(div().font_weight(FontWeight::MEDIUM).child("Screen share quality")).child(
                div().text_size(px(13.)).text_color(p.text_muted).child("Encoded on the GPU (NVENC) when available; what to share is picked in your desktop's dialog."),
            ))
            .child(Button::new("share-fps").label(fps_label).dropdown_menu(move |menu, _, _| {
                let mut m = menu;
                for f in [15u32, 30, 60] {
                    let dir = fps_dir.clone();
                    m = m.item(PopupMenuItem::new(format!("{f} fps")).checked(cur_fps == f).on_click(move |_, _, cx| SettingsView::save(cx, &dir, |s| s.voice.share_fps = f)));
                }
                m
            }))
            .child(Button::new("share-res").label(res_label).dropdown_menu(move |menu, _, _| {
                let mut m = menu;
                for (h, l) in [(720u32, "720p"), (1080, "1080p"), (0, "Source")] {
                    let dir = dir.clone();
                    m = m.item(PopupMenuItem::new(l).checked(cur_h == h).on_click(move |_, _, cx| SettingsView::save(cx, &dir, |s| s.voice.share_height = h)));
                }
                m
            }));
        let cursor = self.switch("share-cursor", "Show mouse pointer in screen shares", None, st.voice.share_cursor, |s, v| s.voice.share_cursor = v, cx);
        div().flex().flex_col().child(col).child(cam).child(share).child(cursor).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn meter_scale() {
        assert_eq!(super::db_frac(-100.), 0.);
        assert_eq!(super::db_frac(0.), 1.);
        assert_eq!(super::db_frac(-50.), 0.5);
        assert_eq!(super::db_frac(-140.), 0.);
    }
}
