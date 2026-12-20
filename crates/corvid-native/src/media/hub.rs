//! Player scheduling for the chat view.
//!
//! Each draw, media elements `touch` their item (what to show) and a paint
//! marker records which ones were actually painted (GPUI's list also renders
//! rows just to measure them; only painted ones are on screen). At the start
//! of the next draw `begin_draw`:
//!
//! - off-screen gifvs are destroyed (their decoder slot frees up);
//! - off-screen user-started videos/audio are paused (a few are kept so
//!   scrolling back resumes where it was, older ones are destroyed);
//! - visible gifvs that want to play get a player while fewer than
//!   `max_auto` are running.
//!
//! Nothing here runs when nothing is visible or playing: no timers, players
//! drive redraws through the wake channel.
// SPDX-License-Identifier: MIT

use super::{Kind, MediaKey, Opts, PlayState, Playback, ProxyMode, Source};
use gpui::RenderImage;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Autoplaying gifvs at once (decoders).
pub const MAX_AUTOPLAY: usize = 4;
/// Paused, off-screen user players kept for resuming.
pub const MAX_PARKED: usize = 3;
pub const SPEEDS: [f64; 3] = [1.0, 1.5, 2.0];

pub type Factory = Box<dyn Fn(&Source, Opts, async_channel::Sender<()>) -> Result<Box<dyn Playback>, String>>;

/// What one media element asks for this draw.
#[derive(Clone, Debug)]
pub struct Spec {
    pub key: MediaKey,
    pub kind: Kind,
    pub src: Source,
    /// Render size in device pixels.
    pub size: (u32, u32),
}

/// What it gets back.
#[derive(Clone, Default)]
pub struct View {
    pub frame: Option<Arc<RenderImage>>,
    pub state: Option<PlayState>,
    /// A player exists (started by the user or autoplaying).
    pub active: bool,
    pub error: Option<String>,
}

struct Entry {
    kind: Kind,
    player: Box<dyn Playback>,
    /// Started by a click (with sound) rather than autoplay.
    user: bool,
    /// Draw number when it went off-screen.
    parked: Option<u64>,
}

pub struct MediaHub {
    factory: Factory,
    wake: async_channel::Sender<()>,
    pub proxy: ProxyMode,
    /// Last volume the user picked (0..=100).
    pub volume: f64,
    pub max_auto: usize,
    /// The item shown in the fullscreen theater.
    pub theater: Option<MediaKey>,
    entries: HashMap<MediaKey, Entry>,
    /// Gifv autoplay wishes from the last draw.
    wishes: HashMap<MediaKey, Spec>,
    painted: Rc<RefCell<HashSet<MediaKey>>>,
    failed: HashMap<MediaKey, String>,
    draw: u64,
    last_begin: Instant,
}

impl MediaHub {
    pub fn new(factory: Factory, wake: async_channel::Sender<()>, proxy: ProxyMode) -> Self {
        MediaHub {
            factory,
            wake,
            proxy,
            volume: 100.,
            max_auto: MAX_AUTOPLAY,
            theater: None,
            entries: HashMap::new(),
            wishes: HashMap::new(),
            painted: Rc::new(RefCell::new(HashSet::new())),
            failed: HashMap::new(),
            draw: 0,
            last_begin: Instant::now(),
        }
    }

    /// The mpv-backed hub.
    pub fn mpv(wake: async_channel::Sender<()>, proxy: ProxyMode) -> Self {
        Self::new(
            Box::new(|src, opts, wake| super::player::Player::open(src.clone(), opts, wake).map(|p| Box::new(p) as Box<dyn Playback>)),
            wake,
            proxy,
        )
    }

    /// Is inline playback possible at all (libmpv + a usable network route)?
    pub fn available(&self) -> bool {
        super::mpv::lib().is_some() && !matches!(self.proxy, ProxyMode::Unsupported(_))
    }

    pub fn painted_set(&self) -> Rc<RefCell<HashSet<MediaKey>>> {
        self.painted.clone()
    }

    pub fn wake_sender(&self) -> async_channel::Sender<()> {
        self.wake.clone()
    }

    /// Start of a draw: act on what was painted in the previous one.
    pub fn begin_draw(&mut self) {
        self.draw += 1;
        self.last_begin = Instant::now();
        let mut painted = std::mem::take(&mut *self.painted.borrow_mut());
        if let Some(t) = self.theater {
            painted.insert(t);
        }
        let draw = self.draw;
        self.entries.retain(|k, e| {
            if painted.contains(k) {
                e.parked = None;
                return true;
            }
            match e.kind {
                Kind::Gifv if !e.user => false,
                _ => {
                    if e.parked.is_none() {
                        e.player.set_paused(true);
                        e.parked = Some(draw);
                    }
                    true
                }
            }
        });
        // Keep only the most recently parked few.
        let mut parked: Vec<(u64, MediaKey)> = self.entries.iter().filter_map(|(k, e)| e.parked.map(|d| (d, *k))).collect();
        if parked.len() > MAX_PARKED {
            parked.sort();
            for (_, k) in &parked[..parked.len() - MAX_PARKED] {
                self.entries.remove(k);
            }
        }
        // Visible gifvs that want to play, oldest message first (stable).
        let mut wishes: Vec<Spec> = self.wishes.drain().map(|(_, s)| s).filter(|s| painted.contains(&s.key) && !self.entries.contains_key(&s.key) && !self.failed.contains_key(&s.key)).collect();
        wishes.sort_by_key(|s| s.key);
        for s in wishes {
            if self.autoplaying() >= self.max_auto {
                break;
            }
            let opts = Opts { video: true, audio: false, looped: true, paused: false, muted: true, volume: 0., size: s.size, proxy: self.proxy.clone() };
            self.create(&s, opts, false);
        }
    }

    fn create(&mut self, s: &Spec, opts: Opts, user: bool) {
        match (self.factory)(&s.src, opts, self.wake.clone()) {
            Ok(player) => {
                self.entries.insert(s.key, Entry { kind: s.kind, player, user, parked: None });
            }
            Err(e) => {
                log::debug!("inline media: {e}");
                self.failed.insert(s.key, e);
            }
        }
    }

    pub fn autoplaying(&self) -> usize {
        self.entries.values().filter(|e| e.kind == Kind::Gifv && !e.user).count()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Called while rendering an item. `want_play`: gifv autoplay wish
    /// (autoplay on + window focused, or hovered).
    pub fn touch(&mut self, spec: &Spec, want_play: bool, in_theater: bool) -> View {
        if spec.kind == Kind::Gifv && want_play {
            self.wishes.insert(spec.key, spec.clone());
        }
        let error = self.failed.get(&spec.key).cloned();
        let Some(e) = self.entries.get(&spec.key) else {
            return View { error, ..Default::default() };
        };
        if in_theater || self.theater != Some(spec.key) {
            e.player.resize(spec.size.0, spec.size.1);
        }
        let mut st = e.player.state();
        if e.kind == Kind::Gifv && !e.user && st.paused == want_play {
            e.player.set_paused(!want_play);
            st.paused = !want_play;
        }
        if let Some(err) = &st.error {
            let err = err.clone();
            self.entries.remove(&spec.key);
            self.failed.insert(spec.key, err.clone());
            return View { error: Some(err), ..Default::default() };
        }
        View { frame: e.player.frame(), state: Some(st), active: true, error }
    }

    /// Does this item still need a player started (for the paint marker:
    /// painting it should wake another draw)?
    pub fn wants_start(&self, key: &MediaKey) -> bool {
        self.wishes.contains_key(key) && !self.entries.contains_key(key) && !self.failed.contains_key(key)
    }

    /// A click on play: start (or resume) with sound; other user-started
    /// media pause.
    pub fn start(&mut self, spec: &Spec) {
        self.failed.remove(&spec.key);
        for (k, e) in self.entries.iter_mut() {
            if *k != spec.key && e.user {
                e.player.set_paused(true);
            }
        }
        if let Some(e) = self.entries.get_mut(&spec.key) {
            e.user = true;
            e.player.set_paused(false);
            return;
        }
        let video = spec.kind != Kind::Audio;
        let looped = spec.kind == Kind::Gifv;
        let opts = Opts {
            video,
            audio: !looped,
            looped,
            paused: false,
            muted: looped,
            volume: self.volume,
            size: spec.size,
            proxy: self.proxy.clone(),
        };
        self.create(spec, opts, true);
    }

    pub fn is_active(&self, key: &MediaKey) -> bool {
        self.entries.contains_key(key)
    }

    pub fn state(&self, key: &MediaKey) -> Option<PlayState> {
        self.entries.get(key).map(|e| e.player.state())
    }

    pub fn toggle(&mut self, spec: &Spec) {
        match self.entries.get(&spec.key).map(|e| e.player.state().paused || e.player.state().eof) {
            Some(true) => self.start(spec),
            Some(false) => {
                if let Some(e) = self.entries.get(&spec.key) {
                    e.player.set_paused(true);
                }
            }
            None => self.start(spec),
        }
    }

    /// Seek to a fraction of the duration.
    pub fn seek_frac(&mut self, key: &MediaKey, frac: f64) {
        if let Some(e) = self.entries.get(key)
            && let Some(d) = e.player.state().duration
        {
            e.player.seek(d * frac.clamp(0., 1.));
        }
    }

    pub fn set_volume(&mut self, key: &MediaKey, v: f64) {
        self.volume = v.clamp(0., 100.);
        if let Some(e) = self.entries.get(key) {
            e.player.set_volume(self.volume);
            if self.volume > 0. && e.player.state().muted {
                e.player.set_muted(false);
            }
        }
    }

    pub fn toggle_mute(&mut self, key: &MediaKey) {
        if let Some(e) = self.entries.get(key) {
            let m = e.player.state().muted;
            e.player.set_muted(!m);
        }
    }

    pub fn cycle_speed(&mut self, key: &MediaKey) {
        if let Some(e) = self.entries.get(key) {
            let cur = e.player.state().speed;
            let i = SPEEDS.iter().position(|s| (s - cur).abs() < 0.01).map(|i| (i + 1) % SPEEDS.len()).unwrap_or(0);
            e.player.set_speed(SPEEDS[i]);
        }
    }

    /// Nothing drew the chat for a while (another view is shown, window
    /// hidden) but players are still producing frames: stop them.
    pub fn idle_check(&mut self, now: Instant) {
        if now.duration_since(self.last_begin) < Duration::from_millis(1000) {
            return;
        }
        let draw = self.draw;
        self.entries.retain(|_, e| {
            if e.kind == Kind::Gifv && !e.user {
                return false;
            }
            if e.parked.is_none() {
                e.player.set_paused(true);
                e.parked = Some(draw);
            }
            true
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.wishes.clear();
        self.failed.clear();
        self.theater = None;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use corvid_discord::model::Id;
    use std::cell::Cell;

    /// A fake player recording calls.
    #[derive(Default)]
    pub struct Fake {
        pub st: RefCell<PlayState>,
        pub resized: Cell<(u32, u32)>,
    }
    struct FakeHandle(Rc<Fake>);
    impl Playback for FakeHandle {
        fn state(&self) -> PlayState {
            self.0.st.borrow().clone()
        }
        fn frame(&self) -> Option<Arc<RenderImage>> {
            None
        }
        fn set_paused(&self, p: bool) {
            self.0.st.borrow_mut().paused = p;
        }
        fn seek(&self, s: f64) {
            self.0.st.borrow_mut().pos = s;
        }
        fn set_volume(&self, v: f64) {
            self.0.st.borrow_mut().volume = v;
        }
        fn set_muted(&self, m: bool) {
            self.0.st.borrow_mut().muted = m;
        }
        fn set_speed(&self, s: f64) {
            self.0.st.borrow_mut().speed = s;
        }
        fn resize(&self, w: u32, h: u32) {
            self.0.resized.set((w, h));
        }
    }

    type Made = Rc<RefCell<Vec<(MediaKey, Rc<Fake>, bool)>>>;

    fn hub() -> (MediaHub, Made) {
        let made: Made = Rc::new(RefCell::new(vec![]));
        let m2 = made.clone();
        let (tx, _rx) = async_channel::bounded(1);
        let factory: Factory = Box::new(move |_src, opts, _| {
            let f = Rc::new(Fake::default());
            {
                let mut st = f.st.borrow_mut();
                st.paused = opts.paused;
                st.muted = opts.muted;
                st.volume = opts.volume;
                st.speed = 1.0;
                st.duration = Some(10.);
            }
            m2.borrow_mut().push((MediaKey(Id(0), 0), f.clone(), opts.audio));
            Ok(Box::new(FakeHandle(f)) as Box<dyn Playback>)
        });
        let mut h = MediaHub::new(factory, tx, ProxyMode::Direct);
        h.max_auto = MAX_AUTOPLAY;
        (h, made)
    }

    fn spec(msg: u64, kind: Kind) -> Spec {
        let url = format!("https://media.discordapp.net/attachments/1/{msg}/x.mp4");
        Spec { key: MediaKey::new(Id(msg), &url), kind, src: Source::url(&url).unwrap(), size: (300, 200) }
    }

    /// One draw: touch the given specs, paint the listed ones.
    fn frame(h: &mut MediaHub, specs: &[Spec], paint: &[usize], want: bool) -> Vec<View> {
        h.begin_draw();
        let views = specs.iter().map(|s| h.touch(s, want, false)).collect();
        let p = h.painted_set();
        for i in paint {
            p.borrow_mut().insert(specs[*i].key);
        }
        views
    }

    #[test]
    fn gifvs_start_only_when_painted_and_capped() {
        let (mut h, made) = hub();
        let s: Vec<Spec> = (1..=6).map(|i| spec(i, Kind::Gifv)).collect();
        // Measured (touched) but never painted: no players.
        frame(&mut h, &s, &[], true);
        frame(&mut h, &s, &[], true);
        assert_eq!(h.len(), 0);
        // All six painted: only MAX_AUTOPLAY start.
        frame(&mut h, &s, &[0, 1, 2, 3, 4, 5], true);
        frame(&mut h, &s, &[0, 1, 2, 3, 4, 5], true);
        assert_eq!(h.autoplaying(), MAX_AUTOPLAY);
        assert_eq!(made.borrow().len(), MAX_AUTOPLAY);
        assert!(made.borrow().iter().all(|(_, _, audio)| !audio), "autoplay never opens audio");
        // Scroll: 0 and 1 go off-screen, freeing two slots for 4 and 5.
        frame(&mut h, &s, &[2, 3, 4, 5], true);
        frame(&mut h, &s, &[2, 3, 4, 5], true);
        assert_eq!(h.autoplaying(), MAX_AUTOPLAY);
        assert!(!h.is_active(&s[0].key) && !h.is_active(&s[1].key));
        assert!(h.is_active(&s[4].key) && h.is_active(&s[5].key));
    }

    #[test]
    fn offscreen_gifvs_are_destroyed_and_nothing_runs_when_idle() {
        let (mut h, _) = hub();
        let s = vec![spec(1, Kind::Gifv)];
        frame(&mut h, &s, &[0], true);
        frame(&mut h, &s, &[0], true);
        assert_eq!(h.len(), 1);
        frame(&mut h, &[], &[], true);
        frame(&mut h, &[], &[], true);
        assert_eq!(h.len(), 0);
    }

    #[test]
    fn autoplay_off_or_unfocused_pauses_gifvs() {
        let (mut h, made) = hub();
        let s = vec![spec(1, Kind::Gifv)];
        frame(&mut h, &s, &[0], true);
        frame(&mut h, &s, &[0], true);
        let f = made.borrow()[0].1.clone();
        assert!(!f.st.borrow().paused);
        frame(&mut h, &s, &[0], false);
        assert!(f.st.borrow().paused, "window lost focus → paused");
        frame(&mut h, &s, &[0], true);
        assert!(!f.st.borrow().paused, "focus back → resumes");
        // With want=false from the start nothing is created.
        let (mut h2, made2) = hub();
        frame(&mut h2, &s, &[0], false);
        frame(&mut h2, &s, &[0], false);
        assert!(made2.borrow().is_empty());
    }

    #[test]
    fn user_video_pauses_offscreen_and_resumes() {
        let (mut h, made) = hub();
        let v = spec(7, Kind::Video);
        frame(&mut h, std::slice::from_ref(&v), &[0], false);
        h.start(&v);
        let f = made.borrow()[0].1.clone();
        assert!(made.borrow()[0].2, "user playback has audio");
        assert!(!f.st.borrow().paused);
        frame(&mut h, std::slice::from_ref(&v), &[0], false);
        assert!(!f.st.borrow().paused);
        // Scrolled away → paused but kept.
        frame(&mut h, &[], &[], false);
        frame(&mut h, &[], &[], false);
        assert!(f.st.borrow().paused);
        assert!(h.is_active(&v.key));
        // Back on screen and play again → same player.
        frame(&mut h, std::slice::from_ref(&v), &[0], false);
        h.toggle(&v);
        assert!(!f.st.borrow().paused);
        assert_eq!(made.borrow().len(), 1);
    }

    #[test]
    fn starting_one_pauses_the_other_and_parking_is_bounded() {
        let (mut h, made) = hub();
        let vs: Vec<Spec> = (10..16).map(|i| spec(i, Kind::Audio)).collect();
        for v in &vs {
            frame(&mut h, std::slice::from_ref(v), &[0], false);
            h.start(v);
        }
        let all = made.borrow().clone();
        assert!(all[..5].iter().all(|(_, f, _)| f.st.borrow().paused), "only the last one plays");
        assert!(!all[5].1.st.borrow().paused);
        // All off-screen: parked players are capped.
        frame(&mut h, &[], &[], false);
        frame(&mut h, &[], &[], false);
        assert!(h.len() <= MAX_PARKED);
    }

    #[test]
    fn controls() {
        let (mut h, made) = hub();
        let v = spec(3, Kind::Audio);
        h.start(&v);
        let f = made.borrow()[0].1.clone();
        h.seek_frac(&v.key, 0.5);
        assert_eq!(f.st.borrow().pos, 5.);
        h.cycle_speed(&v.key);
        assert_eq!(f.st.borrow().speed, 1.5);
        h.cycle_speed(&v.key);
        h.cycle_speed(&v.key);
        assert_eq!(f.st.borrow().speed, 1.0);
        h.set_volume(&v.key, 40.);
        assert_eq!(f.st.borrow().volume, 40.);
        assert_eq!(h.volume, 40.);
        h.toggle(&v);
        assert!(f.st.borrow().paused);
    }

    #[test]
    fn idle_check_stops_players_when_chat_not_drawn() {
        let (mut h, made) = hub();
        let g = spec(1, Kind::Gifv);
        let v = spec(2, Kind::Video);
        frame(&mut h, &[g.clone(), v.clone()], &[0, 1], true);
        frame(&mut h, &[g.clone(), v.clone()], &[0, 1], true);
        h.start(&v);
        assert_eq!(h.len(), 2);
        h.idle_check(Instant::now());
        assert_eq!(h.len(), 2, "recently drawn: keep");
        h.idle_check(Instant::now() + Duration::from_secs(2));
        assert_eq!(h.autoplaying(), 0);
        assert!(made.borrow().iter().find(|(_, _, a)| *a).unwrap().1.st.borrow().paused);
    }
}
