//! Offscreen renders of the demo UI (wgpu headless renderer + real text
//! shaping), no compositor involved. Also the place for interaction tests
//! that need a real window.
//!
//! `CORVID_SHOT_DIR=/some/dir cargo test -p corvid-native shots -- --ignored --test-threads=1`
// SPDX-License-Identifier: MIT

use crate::app::{AppConfig, CorvidApp};
use crate::backend::Backend;
use crate::session::Session;
use crate::settings::UiSettings;
use crate::ui::main_view::MainView;
use gpui::{px, size, AnyWindowHandle, AppContext, Entity, HeadlessAppContext, Keystroke};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

fn out_dir() -> PathBuf {
    let d = std::env::var_os("CORVID_SHOT_DIR").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("corvid-native-shots"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn data_dir() -> PathBuf {
    let d = out_dir().join("data");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn headless(with_renderer: bool) -> HeadlessAppContext {
    let font = ["Noto Sans", "Adwaita Sans", "DejaVu Sans"].iter().copied().next().unwrap();
    let ts = Arc::new(gpui_renderer_wgpu::CosmicTextSystem::new(font));
    let mut cx = if with_renderer {
        HeadlessAppContext::with_platform(ts, Arc::new(crate::assets::Assets), gpui_platform::current_headless_renderer)
    } else {
        HeadlessAppContext::with_asset_source(ts, Arc::new(crate::assets::Assets))
    };
    let dir = data_dir();
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.set_global(UiSettings::default());
        crate::theme::apply(crate::theme::Pal::default(), cx);
        crate::ui::actions::bind(cx);
        let _ = dir;
    });
    cx
}

fn cfg(demo_login: bool) -> AppConfig {
    AppConfig { demo: true, data_dir: data_dir(), proxy: String::new(), backend_ready: false, demo_login, sandbox: None }
}

pub(crate) struct Demo {
    pub(crate) cx: HeadlessAppContext,
    pub(crate) win: AnyWindowHandle,
    pub(crate) main: Entity<MainView>,
    pub(crate) session: Entity<Session>,
}

pub(crate) fn demo(with_renderer: bool) -> Demo {
    let mut cx = headless(with_renderer);
    let mut handles = None;
    let win = cx
        .open_window(size(px(1280.), px(800.)), |window, cx| {
            let (backend, rx) = Backend::demo(data_dir());
            let images = crate::images::create(true, String::new(), cx);
            let session = cx.new(|cx| Session::new(backend, vec![rx], images, cx));
            let cfg = Rc::new(cfg(false));
            let main = cx.new(|cx| MainView::new(session.clone(), cfg, None, window, cx));
            handles = Some((main.clone(), session));
            cx.new(|cx| gpui_component::Root::new(main, window, cx))
        })
        .unwrap();
    let (main, session) = handles.unwrap();
    let mut d = Demo { cx, win: win.into(), main, session };
    d.settle();
    d
}

impl Demo {
    pub(crate) fn settle(&mut self) {
        // Images decode on background tasks; layout needs a couple of frames.
        for _ in 0..4 {
            self.cx.run_until_parked();
            let _ = self.cx.update_window(self.win, |_, window, _| window.refresh());
        }
        self.cx.run_until_parked();
    }

    fn shot(&mut self, name: &str) -> PathBuf {
        self.settle();
        let img = self.cx.capture_screenshot(self.win).expect("render");
        let p = out_dir().join(format!("{name}.png"));
        img.save(&p).unwrap();
        p
    }

    pub(crate) fn keys(&mut self, keys: &'static str) {
        for k in keys.split(' ') {
            let ks = Keystroke::parse(k).unwrap();
            self.cx.update_window(self.win, |_, window, cx| window.dispatch_keystroke(ks, cx)).unwrap();
            self.cx.run_until_parked();
        }
    }

    pub(crate) fn type_text(&mut self, text: &str) {
        for ch in text.chars() {
            let s = ch.to_string();
            let ks = Keystroke { key: s.clone(), key_char: Some(s), modifiers: Default::default() };
            self.cx.update_window(self.win, |_, window, cx| window.dispatch_keystroke(ks, cx)).unwrap();
        }
        self.cx.run_until_parked();
    }

    pub(crate) fn select(&mut self, channel: corvid_discord::Id) {
        let s = self.session.clone();
        self.cx.update(|cx| s.update(cx, |s, cx| s.select_channel(channel, cx)));
        self.settle();
    }

    fn mouse(&mut self, ev: gpui::PlatformInput) {
        self.cx.update_window(self.win, |_, window, cx| {
            window.dispatch_event(ev, cx);
        })
        .unwrap();
        self.cx.run_until_parked();
    }

    fn mouse_move(&mut self, p: gpui::Point<gpui::Pixels>, pressed: bool) {
        let pressed_button = pressed.then_some(gpui::MouseButton::Left);
        self.mouse(gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent { position: p, pressed_button, modifiers: Default::default() }));
    }

    /// Press + release at `p` (`count`: click count of this press).
    pub(crate) fn click(&mut self, p: gpui::Point<gpui::Pixels>, count: usize) {
        self.mouse(gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { button: gpui::MouseButton::Left, position: p, modifiers: Default::default(), click_count: count, first_mouse: false }));
        self.mouse(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { button: gpui::MouseButton::Left, position: p, modifiers: Default::default(), click_count: count }));
        self.settle();
    }

    /// Press at `from`, drag to `to` in steps, release.
    fn drag(&mut self, from: gpui::Point<gpui::Pixels>, to: gpui::Point<gpui::Pixels>) {
        self.mouse_move(from, false);
        self.settle();
        self.mouse(gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { button: gpui::MouseButton::Left, position: from, modifiers: Default::default(), click_count: 1, first_mouse: false }));
        for i in 1..=4 {
            let t = i as f32 / 4.;
            self.mouse_move(gpui::point(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t), true);
            self.settle();
        }
        self.mouse(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { button: gpui::MouseButton::Left, position: to, modifiers: Default::default(), click_count: 1 }));
        self.settle();
    }

    pub(crate) fn messages(&mut self, channel: corvid_discord::Id) -> Vec<corvid_discord::model::Message> {
        let s = self.session.clone();
        self.cx.update(|cx| s.read(cx).store().messages.get(&channel).map(|cm| cm.messages.iter().cloned().collect()).unwrap_or_default())
    }
}

/// Typing + Enter sends; Up on an empty composer edits the last own
/// message; Escape cancels the edit. Runs on the test renderer (no GPU).
#[test]
fn composer_send_edit_cancel() {
    let mut d = demo(false);
    let ch = crate::demo::CH_OFFTOPIC;
    d.select(ch);
    let before = d.messages(ch).len();
    d.type_text("hello from a test");
    d.keys("enter");
    let msgs = d.messages(ch);
    assert_eq!(msgs.len(), before + 1, "message echoed locally");
    let last = msgs.last().unwrap();
    assert_eq!(last.content, "hello from a test");
    assert!(last.local.pending, "pending until confirmed");
    d.cx.advance_clock(Duration::from_millis(400));
    d.cx.run_until_parked();
    let msgs = d.messages(ch);
    let mine = msgs.iter().rev().find(|m| m.content == "hello from a test").unwrap();
    assert!(!mine.local.pending, "confirmed");
    let mine_id = mine.id;
    // Up edits it.
    d.keys("up");
    let editing = d.cx.update(|cx| d.main.read(cx).chat_composer_editing(cx));
    assert_eq!(editing, Some(mine_id));
    // Escape cancels.
    d.keys("escape");
    let editing = d.cx.update(|cx| d.main.read(cx).chat_composer_editing(cx));
    assert_eq!(editing, None);
}

/// Ctrl+K opens the quick switcher, Escape closes it.
#[test]
fn quick_switcher_opens_and_closes() {
    let mut d = demo(false);
    d.select(crate::demo::CH_GENERAL);
    d.keys("ctrl-k");
    assert!(d.cx.update(|cx| d.main.read(cx).overlay_name()) == "switcher");
    d.keys("escape");
    assert!(d.cx.update(|cx| d.main.read(cx).overlay_name()) == "none");
}

/// Alt+Down moves to the next channel.
#[test]
fn alt_down_moves_channel() {
    let mut d = demo(false);
    d.select(crate::demo::CH_GENERAL);
    d.keys("alt-down");
    let now = d.cx.update(|cx| d.session.read(cx).nav.channel);
    assert_ne!(now, Some(crate::demo::CH_GENERAL));
}

type Seg = (corvid_discord::Id, gpui::Bounds<gpui::Pixels>, String);

/// Message text segments fully inside the chat viewport.
fn visible_segments(d: &mut Demo) -> (Entity<crate::ui::chat::ChatView>, Vec<Seg>) {
    let chat = d.cx.update(|cx| d.main.read(cx).chat());
    let (vb, segs) = d.cx.update(|cx| {
        let c = chat.read(cx);
        (c.list.viewport_bounds(), c.painted_segments())
    });
    let segs = segs.into_iter().filter(|(_, b, t)| b.top() >= vb.top() && b.bottom() <= vb.bottom() && !t.trim().is_empty()).collect();
    (chat, segs)
}

fn selected(d: &mut Demo, chat: &Entity<crate::ui::chat::ChatView>) -> String {
    d.cx.update(|cx| chat.read(cx).selected_text(cx))
}

/// Drag selects across messages, Ctrl+C copies it, double-click selects a
/// word, triple-click a paragraph, a plain click elsewhere clears. Runs on
/// the test renderer (real text shaping, no GPU).
#[test]
fn select_text_drag_copy() {
    let mut d = demo(false);
    d.select(crate::demo::CH_GENERAL);
    let (chat, segs) = visible_segments(&mut d);
    // A: a one-line plain paragraph; B: a later message's text, lower down.
    let a = segs.iter().find(|(_, b, t)| t.split(' ').count() >= 3 && t.chars().next().is_some_and(char::is_alphanumeric) && !t.contains('\n') && f32::from(b.size.height) < 30.).cloned().expect("a one-line text segment");
    let b = segs.iter().rev().find(|(m, bb, t)| *m != a.0 && bb.top() > a.1.bottom() + px(40.) && t.trim().len() >= 3).cloned().expect("a later segment");
    let mid = |bb: &gpui::Bounds<gpui::Pixels>| bb.top() + bb.size.height / 2.;

    // Drag from A's first character to the end of B's first line.
    let from = gpui::point(a.1.left() + px(1.), mid(&a.1));
    let to = gpui::point(b.1.right() - px(1.), b.1.top() + px(8.));
    d.drag(from, to);
    let sel = selected(&mut d, &chat);
    assert!(sel.starts_with(&a.2[..4]), "selection {sel:?} starts at A {:?}", a.2);
    assert!(sel.contains('\n'), "spans messages: {sel:?}");
    let b_head = b.2.trim_start_matches('\u{2009}');
    assert!(sel.contains(&b_head[..3.min(b_head.len())]), "selection {sel:?} reaches B {:?}", b.2);

    // Ctrl+C copies it.
    d.cx.update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("old".into())));
    d.keys("ctrl-c");
    let clip = d.cx.update(|cx| cx.read_from_clipboard()).and_then(|c| c.text());
    assert_eq!(clip.as_deref(), Some(sel.as_str()));

    // A plain click (no drag) clears it.
    d.click(gpui::point(a.1.left() + px(5.), mid(&a.1)), 1);
    assert_eq!(selected(&mut d, &chat), "");

    // Double-click: the word under the pointer.
    let first_word: String = a.2.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '\'').collect();
    let p = gpui::point(a.1.left() + px(2.), mid(&a.1));
    d.click(p, 1);
    d.click(p, 2);
    let w = selected(&mut d, &chat);
    assert_eq!(w, first_word, "double-click selects a word");

    // Triple-click: the whole paragraph.
    d.click(p, 3);
    assert_eq!(selected(&mut d, &chat), a.2.replace('\u{2009}', ""));
    d.click(gpui::point(a.1.left() + px(5.), mid(&a.1)), 1);
}

/// Links/spoilers still react to a plain click, but not to a drag that
/// starts on them.
#[test]
fn select_text_keeps_clicks() {
    let mut d = demo(false);
    d.select(crate::demo::CH_GENERAL);
    let msgs = d.messages(crate::demo::CH_GENERAL);
    let spoiler = msgs.iter().find(|m| m.content.contains("||the crow")).map(|m| m.id).expect("spoiler message");
    let chat = d.cx.update(|cx| d.main.read(cx).chat());
    d.cx.update(|cx| chat.update(cx, |c, cx| {
        let ix = c.index[&spoiler];
        c.list.set_follow_mode(gpui::FollowMode::Normal);
        c.list.scroll_to(gpui::ListOffset { item_ix: ix.saturating_sub(1), offset_in_item: px(0.) });
        cx.notify();
    }));
    d.settle();
    let (_, segs) = visible_segments(&mut d);
    let (_, sb, st) = segs.iter().find(|(m, _, t)| *m == spoiler && t.contains("the crow")).cloned().unwrap_or_else(|| panic!("spoiler drawn: {segs:?}"));
    let at = st.find("the crow").unwrap();
    // Roughly where the spoiler starts: proportional to its byte offset.
    let x = sb.left() + sb.size.width * ((at as f32 + 3.) / st.len() as f32);
    let y = sb.top() + sb.size.height / 2.;
    let revealed = |d: &mut Demo| d.cx.update(|cx| chat.read(cx).revealed.get(&spoiler).is_some_and(|s| !s.is_empty()));
    d.drag(gpui::point(x, y), gpui::point(x + px(30.), y));
    assert!(!revealed(&mut d), "a drag does not reveal");
    assert!(!selected(&mut d, &chat).is_empty(), "the drag selected text");
    d.click(gpui::point(x, y), 1);
    assert!(revealed(&mut d), "a click reveals");
    assert_eq!(selected(&mut d, &chat), "", "the click cleared the selection");
}

#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn selection_shot() {
    let mut d = demo(true);
    d.select(crate::demo::CH_GENERAL);
    let (chat, segs) = visible_segments(&mut d);
    let a = segs[segs.len() / 3].clone();
    let b = segs.iter().rev().find(|(m, bb, _)| *m != a.0 && bb.top() > a.1.bottom() + px(60.)).cloned().unwrap();
    d.drag(gpui::point(a.1.left() + px(20.), a.1.top() + px(6.)), gpui::point(b.1.left() + b.1.size.width / 2., b.1.top() + px(6.)));
    let p = d.shot("30-selection");
    eprintln!("{}\n---\n{}", p.display(), selected(&mut d, &chat));
}

#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn shots() {
    let mut d = demo(true);
    let mut out = vec![];
    d.select(crate::demo::CH_GENERAL);
    out.push(d.shot("01-general"));
    d.select(crate::demo::CH_MEDIA);
    out.push(d.shot("02-media"));
    d.select(crate::demo::CH_DEV);
    out.push(d.shot("03-dev"));
    d.select(crate::demo::CH_FORUM);
    out.push(d.shot("03b-forum"));
    let s = d.session.clone();
    d.cx.update(|cx| s.update(cx, |s, cx| s.show_friends(cx)));
    out.push(d.shot("04-friends"));
    d.select(crate::demo::DM_ALICE);
    out.push(d.shot("05-dm"));
    d.select(crate::demo::CH_LOUNGE);
    d.cx.advance_clock(Duration::from_millis(1500));
    out.push(d.shot("06-voice"));
    {
        // DM calls: Alice rings us (popup over the DM list), we answer (the
        // DM call view), our own group call with one person still ringing,
        // then a call we declined that goes on ("Join Call").
        use crate::demo::{DM_ALICE, DM_BRAM, DM_GROUP};
        let s = d.session.clone();
        let exec = |d: &mut Demo, line: &str| {
            let s = d.session.clone();
            d.cx.update(|cx| crate::sandbox::script::exec(&s, line, cx)).unwrap();
        };
        d.select(DM_BRAM);
        exec(&mut d, "call alice");
        out.push(d.shot("06b-incoming-call"));
        d.cx.update(|cx| s.update(cx, |s, cx| s.accept_call(DM_ALICE, cx)));
        d.cx.advance_clock(Duration::from_millis(1500));
        out.push(d.shot("06c-dm-call"));
        d.cx.update(|cx| s.update(cx, |s, cx| s.start_call(DM_GROUP, cx)));
        d.settle();
        d.cx.advance_clock(Duration::from_millis(3200));
        out.push(d.shot("06d-group-call-ringing"));
        d.cx.update(|cx| s.update(cx, |s, cx| s.leave_voice(cx)));
        exec(&mut d, "call bram");
        d.settle();
        d.cx.update(|cx| s.update(cx, |s, cx| s.decline_call(DM_BRAM, cx)));
        d.select(DM_BRAM);
        d.cx.advance_clock(Duration::from_millis(1000));
        out.push(d.shot("06e-join-call"));
        exec(&mut d, "hangup");
        exec(&mut d, &format!("hangup {DM_GROUP}"));
        d.select(crate::demo::CH_LOUNGE);
        d.cx.advance_clock(Duration::from_millis(1500));
    }
    d.select(crate::demo::CH_OFFTOPIC);
    d.type_text("@al");
    out.push(d.shot("07-autocomplete"));
    d.keys("escape");
    d.keys("ctrl-k");
    d.type_text("gen");
    out.push(d.shot("08-switcher"));
    d.keys("escape");
    {
        d.select(crate::demo::CH_GENERAL);
        let s = d.session.clone();
        d.cx.update(|cx| {
            let msg = s.read(cx).store().messages.get(&crate::demo::CH_GENERAL).and_then(|w| w.messages.back()).map(|m| m.id).unwrap_or_default();
            s.update(cx, |_, cx| cx.emit(crate::session::UiRequest::Forward { channel: crate::demo::CH_GENERAL, message: msg }));
        });
        out.push(d.shot("08b-forward"));
        d.keys("escape");
        d.cx.update(|cx| {
            let s = d.session.clone();
            let user = s.read(cx).store().messages.get(&crate::demo::CH_GENERAL).and_then(|w| w.messages.iter().rev().find(|m| m.author.id != s.read(cx).store().me.id)).map(|m| m.author.id).unwrap_or_default();
            s.update(cx, |_, cx| cx.emit(crate::session::UiRequest::Profile { user, guild: Some(crate::demo::G_MAIN) }));
        });
        out.push(d.shot("08c-profile"));
        d.keys("escape");
    }
    d.keys("escape");
    d.keys("ctrl-,");
    out.push(d.shot("09-settings"));
    eprintln!("{}", out.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
}

#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn login_shots() {
    let mut cx = headless(true);
    let mut app = None;
    let win: AnyWindowHandle = cx
        .open_window(size(px(1280.), px(800.)), |window, cx| {
            let view = cx.new(|cx| CorvidApp::new(cfg(true), window, cx));
            app = Some(view.clone());
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
        .into();
    for _ in 0..4 {
        cx.run_until_parked();
        let _ = cx.update_window(win, |_, w, _| w.refresh());
    }
    let p = out_dir().join("10-login.png");
    cx.capture_screenshot(win).unwrap().save(&p).unwrap();
    cx.advance_clock(Duration::from_secs(7));
    for _ in 0..3 {
        cx.run_until_parked();
        let _ = cx.update_window(win, |_, w, _| w.refresh());
    }
    let p2 = out_dir().join("11-login-scanned.png");
    cx.capture_screenshot(win).unwrap().save(&p2).unwrap();
    eprintln!("{}\n{}", p.display(), p2.display());
}


#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn general_pages() {
    let mut d = demo(true);
    d.select(crate::demo::CH_GENERAL);
    let chat = d.cx.update(|cx| d.main.read(cx).chat());
    for i in 1..=7 {
        d.cx.update(|cx| chat.update(cx, |c, cx| {
            c.page(true);
            cx.notify();
        }));
        d.settle();
        d.shot(&format!("20-general-up{i}"));
    }
}

#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn storage_shots() {
    use crate::ui::storage::{Choice, StoragePicker};
    let mut cx = headless(true);
    let mut picker = None;
    let win: AnyWindowHandle = cx
        .open_window(size(px(1280.), px(800.)), |window, cx| {
            let p = cx.new(|cx| StoragePicker::new(corvid_discord::Token::new("demo-token".into()), data_dir(), false, true, window, cx));
            picker = Some(p.clone());
            cx.new(|cx| gpui_component::Root::new(p, window, cx))
        })
        .unwrap()
        .into();
    let picker = picker.unwrap();
    let cases = [
        ("12-storage-keyring", true, Some("KWallet"), Choice::Keyring, false),
        ("13-storage-no-keyring", false, None, Choice::SetupKeyring, false),
        ("14-storage-passphrase", false, None, Choice::Passphrase, false),
        ("15-storage-final-warning", false, None, Choice::SessionOnly, true),
    ];
    for (name, ok, prov, choice, warn) in cases {
        cx.run_until_parked();
        cx.update(|cx| picker.update(cx, |p, cx| p.force(ok, prov, choice, warn, cx)));
        for _ in 0..3 {
            cx.run_until_parked();
            let _ = cx.update_window(win, |_, w, _| w.refresh());
        }
        let p = out_dir().join(format!("{name}.png"));
        cx.capture_screenshot(win).unwrap().save(&p).unwrap();
        eprintln!("{}", p.display());
    }
}

/// Rough frame cost: scroll #general by 40 px per frame, layout + paint +
/// GPU render + readback (the readback makes this an upper bound).
#[test]
#[ignore = "needs a GPU; perf numbers"]
fn scroll_frame_times() {
    let mut d = demo(true);
    d.select(crate::demo::CH_GENERAL);
    let chat = d.cx.update(|cx| d.main.read(cx).chat());
    let mut times = Vec::new();
    for i in 0..240 {
        let dy = if (i / 120) % 2 == 0 { px(-40.) } else { px(40.) };
        let t = std::time::Instant::now();
        d.cx.update(|cx| chat.update(cx, |c, cx| {
            c.list.scroll_by(dy);
            cx.notify();
        }));
        d.cx.run_until_parked();
        let _ = d.cx.capture_screenshot(d.win).unwrap();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
    eprintln!("frames={} p50={:.2}ms p90={:.2}ms p99={:.2}ms max={:.2}ms", times.len(), p(0.5), p(0.9), p(0.99), times[times.len() - 1]);
}

/// Call view: grid (own camera + streamer + avatars with speaking rings),
/// then watching a Go Live stream in focus mode. Demo video is a moving
/// test pattern from the same frame board the decoders write to.
#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn call_shots() {
    let mut d = demo(true);
    let mut out = vec![];
    d.select(crate::demo::CH_LOUNGE);
    d.cx.advance_clock(Duration::from_millis(1500));
    let s = d.session.clone();
    d.cx.update(|cx| s.update(cx, |s, cx| s.show_call(true, cx)));
    assert!(d.cx.update(|cx| s.read(cx).call.open));
    d.cx.update(|cx| s.update(cx, |s, cx| s.toggle_camera(cx)));
    std::thread::sleep(Duration::from_millis(300));
    out.push(d.shot("10-call-grid"));
    d.cx.update(|cx| s.update(cx, |s, cx| s.watch_stream(corvid_discord::Id(106), cx)));
    std::thread::sleep(Duration::from_millis(300));
    out.push(d.shot("11-call-stream"));
    // Our own Go Live (demo: test pattern) next to it.
    d.cx.update(|cx| s.update(cx, |s, cx| s.set_call_focus(None, cx)));
    d.cx.update(|cx| s.update(cx, |s, cx| s.start_share(cx)));
    std::thread::sleep(Duration::from_millis(300));
    out.push(d.shot("12-call-sharing"));
    // Leaving ends all video and closes the view.
    d.cx.update(|cx| s.update(cx, |s, cx| s.leave_voice(cx)));
    assert!(d.cx.update(|cx| !s.read(cx).call.open && s.read(cx).call.streams.is_empty()));
    eprintln!("{}", out.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
}

/// Voice & Audio settings with the mic test meter (level above the
/// sensitivity marker = transmitting) and the camera / share options.
#[test]
#[ignore = "needs a GPU; writes PNGs to $CORVID_SHOT_DIR"]
fn voice_settings_shot() {
    let mut d = demo(true);
    d.select(crate::demo::CH_GENERAL);
    d.keys("ctrl-,");
    let m = d.main.clone();
    let sv = d.cx.update(|cx| m.read(cx).settings_view()).expect("settings open");
    d.cx.update(|cx| sv.update(cx, |v, cx| {
        v.show_voice_with_level(-32., true);
        cx.notify();
    }));
    let p = d.shot("13-voice-settings");
    eprintln!("{}", p.display());
}

/// A window opened around an older message (search result / reply jump)
/// must scroll back down to the present: a "load newer" row at the bottom,
/// the "Jump to present" bar, and sending snaps back to the end.
#[test]
fn detached_window_returns_to_present() {
    use crate::ui::chat::Row;
    let mut d = demo(false);
    let ch = crate::demo::CH_GENERAL;
    d.select(ch);
    let chat = d.cx.update(|cx| d.main.read(cx).chat());
    let backend = d.cx.update(|cx| d.session.read(cx).backend.clone());
    // Scrolled up, then detached: as if jumped to an old message.
    d.cx.update(|cx| chat.update(cx, |c, cx| {
        c.list.set_follow_mode(gpui::FollowMode::Normal);
        c.list.scroll_to(gpui::ListOffset { item_ix: 3, offset_in_item: px(0.) });
        cx.notify();
    }));
    d.settle();
    backend.store().write().messages.get_mut(&ch).unwrap().has_more_after = true;
    backend.emit(corvid_discord::Event::MessagesChanged { channel: ch });
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    let rows = d.cx.update(|cx| chat.read(cx).rows.clone());
    let top = d.cx.update(|cx| chat.read(cx).list.logical_scroll_top().item_ix);
    assert!(matches!(rows[rows.len() - 2], Row::Newer), "load-newer row above the end spacer: {:?}, detached {}, top {top} of {}", &rows[rows.len().saturating_sub(3)..], backend.is_detached(ch), rows.len());
    assert!(backend.is_detached(ch));
    // Scrolling to the bottom shows the row, which loads the newer page
    // (demo: reaches the present).
    d.cx.update(|cx| chat.update(cx, |c, cx| {
        let n = c.rows.len();
        c.list.scroll_to(gpui::ListOffset { item_ix: n.saturating_sub(4), offset_in_item: px(0.) });
        cx.notify();
    }));
    d.settle();
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    assert!(!backend.is_detached(ch), "bottom row fetched the newer messages");
    let rows = d.cx.update(|cx| chat.read(cx).rows.clone());
    assert!(!rows.iter().any(|r| matches!(r, Row::Newer)));
    // Detached again: Jump to present reloads and snaps to the end.
    backend.store().write().messages.get_mut(&ch).unwrap().has_more_after = true;
    backend.emit(corvid_discord::Event::MessagesChanged { channel: ch });
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    d.cx.update(|cx| chat.update(cx, |c, cx| c.jump_to_present(cx)));
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    d.settle();
    assert!(!backend.is_detached(ch));
    let (end, count) = d.cx.update(|cx| {
        let c = chat.read(cx);
        (c.list.logical_scroll_top().item_ix, c.list.item_count())
    });
    assert!(end + 30 >= count, "scrolled to the end ({end} of {count})");
}

/// The message at the top edge of the chat view.
fn top_message(d: &mut Demo, chat: &Entity<crate::ui::chat::ChatView>) -> corvid_discord::Id {
    use crate::ui::chat::Row;
    d.cx.update(|cx| {
        let c = chat.read(cx);
        let top = c.list.logical_scroll_top().item_ix;
        c.rows[top..].iter().find_map(|r| if let Row::Msg { id, .. } = r { Some(*id) } else { None }).expect("a message below the top")
    })
}

/// Scrolled up, the view stays on the same message when the window changes
/// around it: an older page prepended, the window trimmed at the bottom
/// (more than MAX messages), the top message edited / regrouped. These
/// used to jump (gpui re-anchors to the start of a spliced range).
#[test]
fn scrolled_view_stays_put() {
    let mut d = demo(false);
    let ch = crate::demo::CH_GENERAL;
    d.select(ch);
    let chat = d.cx.update(|cx| d.main.read(cx).chat());
    let backend = d.cx.update(|cx| d.session.read(cx).backend.clone());
    let changed = |d: &mut Demo| {
        backend.emit(corvid_discord::Event::MessagesChanged { channel: ch });
        d.cx.advance_clock(Duration::from_millis(50));
        d.settle();
    };
    let n = d.cx.update(|cx| chat.read(cx).rows.len());
    d.cx.update(|cx| chat.update(cx, |c, cx| {
        c.list.set_follow_mode(gpui::FollowMode::Normal);
        c.list.scroll_to(gpui::ListOffset { item_ix: n / 2, offset_in_item: px(0.) });
        cx.notify();
    }));
    d.settle();
    let top = top_message(&mut d, &chat);

    // Older page in front + the same number trimmed off the back.
    {
        let mut s = backend.store().write();
        let first = s.messages[&ch].messages.front().cloned().unwrap();
        let batch = crate::demo::older_batch(&s, ch, &first, 50);
        let w = s.messages.get_mut(&ch).unwrap();
        for m in batch.into_iter().rev() {
            w.messages.push_front(m);
        }
        for _ in 0..50 {
            w.messages.pop_back();
        }
        w.has_more_after = true;
    }
    changed(&mut d);
    assert_eq!(top_message(&mut d, &chat), top, "prepend + trim kept the view");

    // A small wheel step up from there moves to the message just above, not
    // over the freshly loaded (unmeasured) rows above it.
    let (at, prev) = d.cx.update(|cx| {
        let c = chat.read(cx);
        let ix = c.index[&top];
        let b = c.list.bounds_for_item(ix).expect("top row laid out");
        let s = backend.store().read();
        let msgs = &s.messages[&ch].messages;
        let pos = msgs.iter().position(|m| m.id == top).unwrap();
        (gpui::point(b.center().x, b.top() + px(10.)), msgs.range(pos.saturating_sub(3)..=pos).map(|m| m.id).collect::<Vec<_>>())
    });
    d.mouse(gpui::PlatformInput::Scroll(gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(40.))),
        touch_phase: gpui::TouchPhase::Moved,
        ..Default::default()
    }));
    d.settle();
    let now = top_message(&mut d, &chat);
    assert!(prev.contains(&now), "wheel step up landed {now:?}, expected one of {prev:?}");
    let top = now;

    // Keep wheeling up through the rest of that page: no step skips rows.
    let pos_of = |d: &mut Demo, id| d.cx.update(|_| backend.store().read().messages[&ch].messages.iter().position(|m| m.id == id).unwrap());
    let mut last = pos_of(&mut d, top);
    for step in 0..15 {
        let at = d.cx.update(|cx| {
            let c = chat.read(cx);
            let b = c.list.bounds_for_item(c.list.logical_scroll_top().item_ix).expect("top row laid out");
            gpui::point(b.center().x, b.top() + px(10.))
        });
        d.mouse(gpui::PlatformInput::Scroll(gpui::ScrollEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(40.))),
            touch_phase: gpui::TouchPhase::Moved,
            ..Default::default()
        }));
        d.settle();
        let t = top_message(&mut d, &chat);
        let p = pos_of(&mut d, t);
        assert!(p <= last && last - p <= 3, "step {step}: wheel moved from message {last} to {p}");
        last = p;
    }
    // Back to where the next checks expect.
    d.cx.update(|cx| chat.update(cx, |c, cx| {
        let ix = c.index[&top];
        c.list.scroll_to(gpui::ListOffset { item_ix: ix, offset_in_item: px(0.) });
        cx.notify();
    }));
    d.settle();

    // Newer page at the back + trimmed off the front.
    {
        let mut s = backend.store().write();
        let w = s.messages.get_mut(&ch).unwrap();
        for _ in 0..30 {
            w.messages.pop_front();
        }
        w.has_more_before = true;
    }
    changed(&mut d);
    assert_eq!(top_message(&mut d, &chat), top, "front trim kept the view");

    // The top message is edited (its row key changes).
    {
        let mut s = backend.store().write();
        let w = s.messages.get_mut(&ch).unwrap();
        let m = w.messages.iter_mut().find(|m| m.id == top).unwrap();
        m.content.push_str(" (edited in test)");
    }
    changed(&mut d);
    assert_eq!(top_message(&mut d, &chat), top, "edit kept the view");

    // At the very top, a loaded page keeps the old first message in view
    // instead of staying on the loading row.
    d.cx.update(|cx| chat.update(cx, |c, cx| {
        c.list.scroll_to(gpui::ListOffset { item_ix: 0, offset_in_item: px(0.) });
        cx.notify();
    }));
    d.settle();
    let first = d.cx.update(|cx| backend.store().read().messages[&ch].messages.front().map(|m| m.id).unwrap());
    d.cx.advance_clock(Duration::from_millis(500));
    d.settle();
    let loaded_first = d.cx.update(|cx| backend.store().read().messages[&ch].messages.front().map(|m| m.id).unwrap());
    assert_ne!(first, loaded_first, "the loading row fetched a page");
    assert_eq!(top_message(&mut d, &chat), first, "view stayed on the previous first message");
}
