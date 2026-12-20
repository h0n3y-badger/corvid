//! The logged-in session: backend, navigation, voice, caches and the event
//! pump that turns `corvid_discord::Event`s into coalesced redraw hints.
// SPDX-License-Identifier: MIT

use crate::backend::{Backend, BackendRc};
use crate::images::ImagesHandle;
use crate::md::MdCache;
use crate::settings::UiSettings;
use corvid_discord::model::*;
use corvid_discord::{ConnectionState, Event};
use gpui::{App, AppContext as _, Context, EventEmitter, SharedString, Task};
use corvid_discord::stream::{StreamEvent, StreamInfo, StreamKey};
use corvid_voice::{Capture, FrameBoard, StreamConnectInfo, StreamRole, VideoKey};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// What changed in one pump batch. Views look at the parts they show.
#[derive(Default, Clone, Debug)]
pub struct Changes {
    pub all: bool,
    pub guilds: bool,
    pub channels: bool,
    pub messages: HashSet<Id>,
    pub typing: HashSet<Id>,
    pub members: bool,
    pub member_list: bool,
    pub presence: bool,
    pub voice: bool,
    /// DM calls (ringing, start, end).
    pub calls: bool,
    pub read_state: bool,
    pub relationships: bool,
    pub nav: bool,
    pub settings: bool,
    pub errors: Vec<String>,
    pub logged_out: Option<String>,
}

impl Changes {
    pub fn sidebar(&self) -> bool {
        self.all || self.guilds || self.channels || self.read_state || self.voice || self.nav || self.settings || self.presence
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum VoiceStatus {
    Idle,
    Connecting,
    Connected,
    Failed(String),
}

pub struct VoiceUi {
    pub guild: Option<Id>,
    pub channel: Option<Id>,
    pub status: VoiceStatus,
    pub ping: Option<u32>,
    pub e2ee: Option<Option<u16>>,
    pub speaking: HashSet<Id>,
    pub self_speaking: bool,
    pub mute: bool,
    pub deaf: bool,
    /// Users whose camera video is coming in.
    pub video: HashSet<Id>,
    /// Our camera is on.
    pub camera: bool,
    /// When we joined (Unix ms), for the call timer.
    pub joined_ms: Option<u64>,
    handle: Option<corvid_voice::VoiceHandle>,
    _task: Option<Task<()>>,
}

impl Default for VoiceUi {
    fn default() -> Self {
        VoiceUi {
            guild: None,
            channel: None,
            status: VoiceStatus::Idle,
            ping: None,
            e2ee: None,
            speaking: HashSet::new(),
            self_speaking: false,
            mute: false,
            deaf: false,
            video: HashSet::new(),
            camera: false,
            joined_ms: None,
            handle: None,
            _task: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HomeTab {
    #[default]
    Online,
    All,
    Pending,
    Blocked,
}

#[derive(Default)]
pub struct Nav {
    /// None = home (DMs / friends).
    pub guild: Option<Id>,
    /// None in home = the friends page.
    pub channel: Option<Id>,
    pub home_tab: HomeTab,
    last: HashMap<Option<Id>, Id>,
    /// A message to scroll to and flash (reply jumps, search results).
    pub highlight: Option<(Id, Id)>,
}

pub struct Session {
    pub backend: BackendRc,
    pub images: ImagesHandle,
    pub md: MdCache,
    pub nav: Nav,
    pub voice: VoiceUi,
    pub call: CallUi,
    pub ring: RingUi,
    pub connection: ConnectionState,
    pub window_active: bool,
    pub ready: bool,
    _pumps: Vec<Task<()>>,
    _demo: Option<Task<()>>,
    /// The debug sandbox's chatter, autosave, script and control socket.
    _sandbox: Option<crate::sandbox::life::Life>,
}

impl EventEmitter<Changes> for Session {}

/// Requests for window-level UI (overlays) from anywhere.
#[derive(Clone, Debug)]
pub enum UiRequest {
    OpenSettings,
    QuickSwitcher,
    /// Full-window image viewer. `url`: a large sized variant; `original`: the source.
    Lightbox { url: String, original: String, width: u32, height: u32 },
    /// A masked link: show the real URL and ask first.
    ConfirmUrl(String),
    /// The forward dialog for a message.
    Forward { channel: Id, message: Id },
    /// A user's profile (in the context of `guild`, for nick / roles).
    Profile { user: Id, guild: Option<Id> },
}

impl EventEmitter<UiRequest> for Session {}

impl Session {
    pub fn new(backend: Backend, receivers: Vec<async_channel::Receiver<Event>>, images: ImagesHandle, cx: &mut Context<Self>) -> Self {
        let backend = Rc::new(backend);
        let mut pumps = vec![];
        for rx in receivers {
            pumps.push(cx.spawn(async move |this, cx| {
                while let Ok(ev) = rx.recv().await {
                    let mut batch = vec![ev];
                    // Coalesce one frame's worth of events.
                    cx.background_executor().timer(Duration::from_millis(8)).await;
                    while let Ok(e) = rx.try_recv() {
                        batch.push(e);
                    }
                    if this.update(cx, |s, cx| s.handle(batch, cx)).is_err() {
                        break;
                    }
                }
            }));
        }
        let demo = backend.is_demo().then(|| Self::demo_life(cx));
        let sandbox = backend.sandbox_ref().cloned().map(|sb| crate::sandbox::life::start(sb, cx));
        let ready = backend.is_demo();
        let mut s = Session {
            backend,
            images,
            md: MdCache::default(),
            nav: Nav::default(),
            voice: VoiceUi::default(),
            call: CallUi::new(),
            ring: RingUi::default(),
            connection: if ready { ConnectionState::Connected } else { ConnectionState::Connecting },
            window_active: true,
            ready,
            _pumps: pumps,
            _demo: demo,
            _sandbox: sandbox,
        };
        if s.ready {
            s.select_guild(Some(crate::demo::G_MAIN), cx);
        }
        s
    }

    /// Demo: typing indicators for the first minute, then quiet (so idle CPU
    /// can be measured).
    fn demo_life(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            for _ in 0..12 {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let ok = this.update(cx, |s, _| {
                    crate::demo::refresh_typing(&mut s.backend.store().write());
                    let _ = s.backend.local_tx.try_send(Event::TypingChanged { channel: crate::demo::CH_GENERAL });
                });
                if ok.is_err() {
                    return;
                }
            }
        })
    }

    pub fn store(&self) -> parking_lot::RwLockReadGuard<'_, corvid_discord::Store> {
        self.backend.store().read()
    }

    fn handle(&mut self, batch: Vec<Event>, cx: &mut Context<Self>) {
        let mut ch = Changes::default();
        for ev in batch {
            match ev {
                Event::Connection(state) => {
                    if let ConnectionState::LoggedOut(why) = &state {
                        ch.logged_out = Some(why.clone());
                    }
                    if state == ConnectionState::Connected && !self.ready {
                        self.ready = true;
                    }
                    self.connection = state;
                    ch.all = true;
                }
                Event::Ready => {
                    let first = !self.ready || self.nav.channel.is_none() && self.nav.guild.is_none();
                    self.ready = true;
                    ch.all = true;
                    if first {
                        self.select_guild(None, cx);
                    }
                }
                Event::GuildChanged(_) | Event::GuildRemoved(_) => ch.guilds = true,
                Event::ChannelChanged(_) | Event::ChannelRemoved(_) => ch.channels = true,
                Event::MessagesChanged { channel } => {
                    ch.messages.insert(channel);
                    ch.read_state = true;
                }
                Event::Mentioned { channel, message } => {
                    ch.read_state = true;
                    self.notify_message(channel, message, true, cx);
                }
                Event::MessageNotify { channel, message } => {
                    ch.read_state = true;
                    self.notify_message(channel, message, false, cx);
                }
                Event::TypingChanged { channel } => {
                    ch.typing.insert(channel);
                }
                Event::ReadStateChanged { .. } => ch.read_state = true,
                Event::PresenceChanged { .. } | Event::UserChanged { .. } => ch.presence = true,
                Event::MembersChanged { .. } => ch.members = true,
                Event::MemberListChanged { .. } => ch.member_list = true,
                Event::RelationshipsChanged => ch.relationships = true,
                Event::VoiceStatesChanged { .. } => ch.voice = true,
                Event::CallChanged { .. } => {
                    ch.calls = true;
                    ch.voice = true;
                }
                Event::VoiceServer(info) => {
                    self.connect_voice(info, cx);
                    ch.voice = true;
                }
                Event::Stream(e) => {
                    self.stream_event(e, cx);
                    ch.voice = true;
                }
                Event::SettingsChanged => ch.settings = true,
                Event::Error(e) => ch.errors.push(e),
            }
        }
        if ch.calls || ch.voice || ch.all {
            self.update_calls(cx);
        }
        cx.emit(ch);
        cx.notify();
    }

    fn notify_message(&mut self, channel: Id, message: Id, mention: bool, cx: &mut Context<Self>) {
        let st = cx.global::<UiSettings>().clone();
        if !st.desktop_notifications {
            return;
        }
        // Looking at it already: no notification.
        if self.window_active && self.nav.channel == Some(channel) {
            return;
        }
        let (title, body, ok) = {
            let s = self.store();
            let Some(c) = s.channels.get(&channel) else { return };
            let is_dm = c.kind.is_private();
            let muted = s.is_channel_muted(channel) || c.guild_id.is_some_and(|g| s.guild_settings.get(&g).is_some_and(|x| x.muted));
            let ok = (is_dm && st.notify_dms || mention && st.notify_mentions) && !(muted && !mention);
            let Some(m) = s.messages.get(&channel).and_then(|cm| cm.messages.iter().rev().find(|m| m.id == message)) else { return };
            let author = s.display_name(c.guild_id, m.author.id);
            let title = match c.guild_id.and_then(|g| s.guilds.get(&g)) {
                Some(g) => format!("{author} (#{}, {})", s.channel_name(channel), g.name),
                None if c.kind == ChannelKind::GroupDm => format!("{author} ({})", s.channel_name(channel)),
                None => author,
            };
            let mut body: String = m.content.chars().take(180).collect();
            if body.is_empty() && !m.attachments.is_empty() {
                body = format!("Sent {} attachment(s)", m.attachments.len());
            }
            (title, body, ok)
        };
        if ok {
            cx.show_system_notification(gpui::SystemNotification {
                tag: SharedString::from(format!("corvid:{channel}")),
                title: title.into(),
                body: body.into(),
                actions: vec![],
            });
        }
    }

    // ---- navigation -------------------------------------------------------

    pub fn select_guild(&mut self, guild: Option<Id>, cx: &mut Context<Self>) {
        self.call.open = false;
        self.nav.guild = guild;
        let target = self.nav.last.get(&guild).copied().filter(|c| self.store().channels.contains_key(c)).or_else(|| match guild {
            None => None, // friends page
            Some(g) => self.first_channel(g),
        });
        match target {
            Some(c) => self.select_channel(c, cx),
            None => {
                self.nav.channel = None;
                cx.emit(Changes { nav: true, ..Default::default() });
                cx.notify();
            }
        }
    }

    fn first_channel(&self, g: Id) -> Option<Id> {
        let s = self.store();
        let tree = s.channel_tree(g);
        if let Some(sys) = s.guilds.get(&g).and_then(|g| g.system_channel_id).filter(|c| s.channels.contains_key(c)) {
            return Some(sys);
        }
        tree.uncategorized
            .iter()
            .chain(tree.categories.iter().flat_map(|(_, k)| k.iter()))
            .copied()
            .find(|c| s.channels.get(c).is_some_and(|ch| ch.kind.has_messages() && !ch.kind.is_voice()))
    }

    pub fn select_channel(&mut self, channel: Id, cx: &mut Context<Self>) {
        let (guild, has_messages, kind) = {
            let s = self.store();
            let Some(c) = s.channels.get(&channel) else { return };
            (c.guild_id, c.kind.has_messages(), c.kind)
        };
        if kind.is_voice() {
            // Discord: clicking a voice channel joins it (its text chat is a
            // separate button); keep the current text channel. Clicking the
            // channel we are already in opens the call view.
            if self.voice.channel == Some(channel) {
                self.show_call(true, cx);
            } else {
                self.join_voice(guild, channel, cx);
            }
            return;
        }
        let forum = matches!(kind, ChannelKind::Forum | ChannelKind::Media);
        if !has_messages && !forum {
            return;
        }
        self.call.open = false;
        self.nav.guild = guild;
        self.nav.channel = Some(channel);
        self.nav.last.insert(guild, channel);
        if !forum {
            self.backend.ensure_messages(cx, channel);
        }
        self.backend.focus_channel(guild, channel);
        cx.emit(Changes { nav: true, ..Default::default() });
        cx.notify();
    }

    /// A voice / stage channel's text chat (Discord's chat bubble): shown in
    /// the chat view, closing the call view if it was open.
    pub fn open_chat(&mut self, channel: Id, cx: &mut Context<Self>) {
        let guild = self.store().channels.get(&channel).map(|c| c.guild_id);
        let Some(guild) = guild else { return };
        self.call.open = false;
        self.nav.guild = guild;
        self.nav.channel = Some(channel);
        self.nav.last.insert(guild, channel);
        self.backend.ensure_messages(cx, channel);
        self.backend.focus_channel(guild, channel);
        cx.emit(Changes { nav: true, ..Default::default() });
        cx.notify();
    }

    pub fn show_friends(&mut self, cx: &mut Context<Self>) {
        self.nav.guild = None;
        self.nav.channel = None;
        self.nav.last.remove(&None);
        cx.emit(Changes { nav: true, ..Default::default() });
        cx.notify();
    }

    /// Jump to a message (reply bar click): load around it, then highlight.
    pub fn jump_to(&mut self, channel: Id, message: Id, cx: &mut Context<Self>) {
        if self.nav.channel != Some(channel) {
            self.select_channel(channel, cx);
        }
        let loaded = self.store().messages.get(&channel).is_some_and(|c| c.messages.iter().any(|m| m.id == message));
        if !loaded {
            self.backend.load_around(cx, channel, message);
        }
        self.nav.highlight = Some((channel, message));
        cx.emit(Changes { nav: true, ..Default::default() });
        cx.notify();
    }

    /// Ordered list of navigable text channels in the current guild (or DMs).
    pub fn channel_order(&self) -> Vec<Id> {
        let s = self.store();
        match self.nav.guild {
            None => s.private_channels_sorted(),
            Some(g) => {
                let tree = s.channel_tree(g);
                let mut out = vec![];
                for c in tree.uncategorized.iter().chain(tree.categories.iter().flat_map(|(_, k)| k.iter())) {
                    if s.channels.get(c).is_some_and(|ch| ch.kind.has_messages() && !ch.kind.is_voice()) {
                        out.push(*c);
                        out.extend(active_threads(&s, *c));
                    }
                }
                out
            }
        }
    }

    // ---- voice ----------------------------------------------------------

    pub fn join_voice(&mut self, guild: Option<Id>, channel: Id, cx: &mut Context<Self>) {
        if self.voice.channel == Some(channel) {
            return;
        }
        self.leave_voice(cx);
        self.voice.guild = guild;
        self.voice.channel = Some(channel);
        self.voice.status = VoiceStatus::Connecting;
        self.voice.joined_ms = Some(crate::fmt::now_ms() as u64);
        self.backend.set_voice_state(guild, Some(channel), self.voice.mute, self.voice.deaf);
        if self.backend.is_demo() {
            // Someone talks: Bram in voice channels, the other side in a DM.
            let speaker = match self.store().channels.get(&channel) {
                Some(c) if c.kind.is_private() => c.recipient_ids.first().copied().unwrap_or(Id(102)),
                _ => Id(102),
            };
            self.voice._task = Some(Self::demo_voice(speaker, cx));
            self.demo_remote_video(cx);
        }
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    fn connect_voice(&mut self, info: VoiceConnectInfo, cx: &mut Context<Self>) {
        if self.backend.is_demo() || self.voice.channel != Some(info.channel_id) {
            return;
        }
        let cfg = cx.global::<UiSettings>().voice.to_config();
        let (handle, rx) = corvid_voice::VoiceHandle::connect_with_board(info, cfg, self.call.board.clone());
        handle.set_mute(self.voice.mute);
        handle.set_deaf(self.voice.deaf);
        for (u, v) in &cx.global::<UiSettings>().user_volumes {
            if let Ok(id) = u.parse() {
                handle.set_user_volume(id, *v);
            }
        }
        self.voice.handle = Some(handle);
        self.voice._task = Some(cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                if this.update(cx, |s, cx| s.voice_event(ev, cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn voice_event(&mut self, ev: corvid_voice::VoiceEvent, cx: &mut Context<Self>) {
        use corvid_voice::VoiceEvent::*;
        match ev {
            Connecting => self.voice.status = VoiceStatus::Connecting,
            Connected => self.voice.status = VoiceStatus::Connected,
            Disconnected(why) => {
                self.voice.status = if why.is_empty() { VoiceStatus::Idle } else { VoiceStatus::Failed(why) };
                self.voice.speaking.clear();
            }
            Speaking { user, speaking } => {
                if speaking {
                    self.voice.speaking.insert(user);
                } else {
                    self.voice.speaking.remove(&user);
                }
            }
            SelfSpeaking(b) => self.voice.self_speaking = b,
            Ping(ms) => self.voice.ping = Some(ms),
            E2ee(v) => self.voice.e2ee = Some(v),
            Video { user, active } => {
                if active {
                    self.voice.video.insert(user);
                } else {
                    self.voice.video.remove(&user);
                    self.call.board.remove(VideoKey::Camera(user.0));
                }
            }
            LocalVideoEnded(why) => {
                if self.voice.camera {
                    self.voice.camera = false;
                    self.send_voice_state();
                    if let Some(why) = why {
                        cx.emit(Changes { errors: vec![format!("Camera: {why}")], ..Default::default() });
                    }
                }
            }
            Error(e) => {
                cx.emit(Changes { errors: vec![format!("Voice: {e}")], ..Default::default() });
            }
        }
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    /// Demo voice: connect, report ping/E2EE, make people talk.
    fn demo_voice(speaker: Id, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            use corvid_voice::VoiceEvent::*;
            let step = |ev| {
                let this = this.clone();
                move |cx: &mut gpui::AsyncApp| this.update(cx, |s, cx| s.voice_event(ev, cx)).is_ok()
            };
            cx.background_executor().timer(Duration::from_millis(500)).await;
            if !step(Connected)(cx) || !step(Ping(31))(cx) || !step(E2ee(Some(1)))(cx) {
                return;
            }
            let bram = speaker;
            for i in 0u32..240 {
                cx.background_executor().timer(Duration::from_millis(900)).await;
                let speaking = i % 3 != 2;
                if !step(Speaking { user: bram, speaking })(cx) {
                    return;
                }
                if i % 7 == 0 && !step(Ping(28 + (i % 5) * 3))(cx) {
                    return;
                }
            }
            let _ = step(Speaking { user: bram, speaking: false })(cx);
        })
    }

    pub fn leave_voice(&mut self, cx: &mut Context<Self>) {
        if self.voice.channel.is_none() {
            return;
        }
        self.end_video(cx);
        if let Some(h) = self.voice.handle.take() {
            h.disconnect();
        }
        self.voice._task = None;
        let left = self.voice.channel;
        self.backend.set_voice_state(None, None, self.voice.mute, self.voice.deaf);
        if let Some(c) = left {
            self.backend.left_voice(cx, c);
        }
        self.ring.pending = None;
        self.ring._pending_task = None;
        let (mute, deaf) = (self.voice.mute, self.voice.deaf);
        self.voice = VoiceUi { mute, deaf, ..Default::default() };
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.voice.mute = !self.voice.mute;
        if !self.voice.mute && self.voice.deaf {
            self.voice.deaf = false;
        }
        self.push_voice_flags(cx);
    }

    pub fn toggle_deaf(&mut self, cx: &mut Context<Self>) {
        self.voice.deaf = !self.voice.deaf;
        // Discord: deafen implies mute; undeafen restores.
        self.voice.mute = self.voice.deaf;
        self.push_voice_flags(cx);
    }

    fn push_voice_flags(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = &self.voice.handle {
            h.set_mute(self.voice.mute);
            h.set_deaf(self.voice.deaf);
        }
        self.send_voice_state();
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    pub fn set_ptt(&self, pressed: bool) {
        if let Some(h) = &self.voice.handle {
            h.set_ptt(pressed);
        }
    }

    pub fn set_user_volume(&mut self, user: Id, volume: f32, cx: &mut Context<Self>) {
        if let Some(h) = &self.voice.handle {
            h.set_user_volume(user, volume);
        }
        let dir = self.backend.data_dir.clone();
        let s = cx.global_mut::<UiSettings>();
        s.user_volumes.insert(user.to_string(), volume);
        s.save(&dir);
    }

    /// Pick an input (`input`) or output device (None = system default),
    /// saved and applied to a live call.
    pub fn set_audio_device(&mut self, input: bool, name: Option<String>, cx: &mut Context<Self>) {
        let dir = self.backend.data_dir.clone();
        let s = cx.global_mut::<UiSettings>();
        if input {
            s.voice.input_device = name;
        } else {
            s.voice.output_device = name;
        }
        s.save(&dir);
        self.apply_voice_config(cx);
        cx.notify();
    }

    pub fn apply_voice_config(&self, cx: &App) {
        if let Some(h) = &self.voice.handle {
            h.set_config(cx.global::<UiSettings>().voice.to_config());
        }
    }

    /// Open the page on discord.com in the system browser, for the few
    /// things corvid has no native UI for (server settings). Camera and
    /// screen share are native: see the call view.
    pub fn open_in_web(&mut self, guild: Option<Id>, channel: Option<Id>, cx: &mut Context<Self>) {
        let url = match (guild, channel) {
            (Some(g), Some(c)) => format!("https://discord.com/channels/{g}/{c}"),
            (None, Some(c)) => format!("https://discord.com/channels/@me/{c}"),
            _ => "https://discord.com/channels/@me".into(),
        };
        cx.open_url(&url);
    }

    pub fn emit_error(&self, msg: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(Changes { errors: vec![msg.into()], ..Default::default() });
    }
}

/// Active (non-archived) threads under a channel, newest first.
pub fn active_threads(s: &corvid_discord::Store, parent: Id) -> Vec<Id> {
    s.active_threads(parent)
}

/// Open media externally: mpv when installed, else the desktop handler.
pub fn open_media(url: &str, cx: &App) {
    let has_mpv = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join("mpv").is_file()))
        .unwrap_or(false);
    if has_mpv {
        let spawned = std::process::Command::new("mpv")
            .arg("--force-window=immediate")
            .arg("--")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return;
        }
    }
    cx.open_url(url);
}

// ---- call view: camera, Go Live, watching ---------------------------------

/// A Go Live stream we send or watch: the gateway's STREAM_CREATE and
/// STREAM_SERVER_UPDATE are paired here, then a second voice connection
/// opens to the stream's server.
pub struct StreamConn {
    pub role: StreamRole,
    info: Option<StreamInfo>,
    server: Option<(String, String)>,
    handle: Option<corvid_voice::VoiceHandle>,
    /// Our screen capture, until the stream connection takes it.
    capture: Option<Capture>,
    pub connected: bool,
    _task: Option<Task<()>>,
}

/// State behind the call view.
pub struct CallUi {
    /// Show the call view in the main area (instead of chat).
    pub open: bool,
    /// The tile shown large; None = grid.
    pub focus: Option<VideoKey>,
    /// Decoded video of everything in the call, read by the call view.
    pub board: Arc<FrameBoard>,
    /// Our Go Live stream and streams we watch.
    pub streams: HashMap<StreamKey, StreamConn>,
    /// The portal picker is open.
    pub picking: bool,
    /// Our Go Live stream withholds other apps' audio.
    pub stream_audio_off: bool,
    /// Demo mode: synthetic video sources (stop flags).
    demo: HashMap<VideoKey, Arc<AtomicBool>>,
}

impl CallUi {
    fn new() -> Self {
        CallUi { open: false, focus: None, board: FrameBoard::new(), streams: HashMap::new(), picking: false, stream_audio_off: false, demo: HashMap::new() }
    }

    /// Our own stream, if we are live.
    pub fn sharing(&self, me: Id) -> Option<&StreamKey> {
        self.streams.iter().find(|(k, c)| k.owner == me && c.role == StreamRole::Send).map(|(k, _)| k)
    }

    pub fn watching(&self, owner: Id) -> bool {
        self.streams.iter().any(|(k, c)| k.owner == owner && c.role == StreamRole::Watch)
    }

    fn stop_demo(&mut self, key: VideoKey) {
        if let Some(f) = self.demo.remove(&key) {
            f.store(true, Ordering::Relaxed);
        }
        self.board.remove(key);
    }
}

impl Drop for CallUi {
    fn drop(&mut self) {
        for f in self.demo.values() {
            f.store(true, Ordering::Relaxed);
        }
    }
}

/// Synthetic moving test pattern into the board at 15 fps (demo mode and
/// offscreen screenshots).
fn demo_pump(board: Arc<FrameBoard>, key: VideoKey, w: u32, h: u32) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let _ = std::thread::Builder::new().name("corvid-demo-video".into()).spawn(move || {
        let mut n = 0u32;
        while !s2.load(Ordering::Relaxed) {
            let f = corvid_voice::video::source::test_pattern(w, h, n);
            if let Some((pw, ph, px)) = f.to_bgra_preview(w) {
                board.put(key, pw, ph, px);
            }
            n = n.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(66));
        }
    });
    stop
}

impl Session {
    pub fn me(&self) -> Id {
        self.store().me.id
    }

    pub fn show_call(&mut self, open: bool, cx: &mut Context<Self>) {
        self.call.open = open && self.voice.channel.is_some();
        if !self.call.open {
            self.call.focus = None;
        }
        cx.emit(Changes { voice: true, nav: true, ..Default::default() });
        cx.notify();
    }

    pub fn set_call_focus(&mut self, focus: Option<VideoKey>, cx: &mut Context<Self>) {
        self.call.focus = focus;
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    /// Main gateway voice state including `self_video`.
    fn send_voice_state(&self) {
        let Some(ch) = self.voice.channel else { return };
        match self.backend.client() {
            Some(c) => c.set_voice_state_video(self.voice.guild, Some(ch), self.voice.mute, self.voice.deaf, self.voice.camera),
            None => self.backend.set_voice_state(self.voice.guild, Some(ch), self.voice.mute, self.voice.deaf),
        }
    }

    pub fn toggle_camera(&mut self, cx: &mut Context<Self>) {
        if self.voice.channel.is_none() {
            return;
        }
        if self.voice.camera {
            self.voice.camera = false;
            if let Some(h) = &self.voice.handle {
                h.stop_video();
            }
            self.call.stop_demo(VideoKey::LocalCamera);
            self.send_voice_state();
            cx.emit(Changes { voice: true, ..Default::default() });
            cx.notify();
            return;
        }
        if self.backend.is_demo() {
            self.voice.camera = true;
            let stop = demo_pump(self.call.board.clone(), VideoKey::LocalCamera, 640, 360);
            self.call.demo.insert(VideoKey::LocalCamera, stop);
            cx.emit(Changes { voice: true, ..Default::default() });
            cx.notify();
            return;
        }
        let node = cx.global::<UiSettings>().voice.camera;
        let opts = cx.global::<UiSettings>().voice.camera_options();
        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(async move { Capture::camera(node) }).await;
            let _ = this.update(cx, |s, cx| {
                match res {
                    Ok(cap) => match &s.voice.handle {
                        Some(h) => match h.start_video(cap, opts) {
                            Ok(()) => {
                                s.voice.camera = true;
                                s.send_voice_state();
                            }
                            Err(e) => s.emit_error(format!("Camera: {e}"), cx),
                        },
                        None => s.emit_error("Camera: not connected to voice yet", cx),
                    },
                    Err(e) => s.emit_error(format!("Camera: {e}"), cx),
                }
                cx.emit(Changes { voice: true, ..Default::default() });
                cx.notify();
            });
        })
        .detach();
    }

    /// Go Live: the compositor's picker (xdg-desktop-portal) chooses what
    /// to share, then op 18 asks Discord for a stream server.
    pub fn start_share(&mut self, cx: &mut Context<Self>) {
        let Some(channel) = self.voice.channel else { return };
        let me = self.me();
        if self.call.sharing(me).is_some() || self.call.picking {
            return;
        }
        let guild = self.voice.guild;
        let key = StreamKey { guild, channel, owner: me };
        if self.backend.is_demo() {
            let stop = demo_pump(self.call.board.clone(), VideoKey::LocalScreen, 1280, 720);
            self.call.demo.insert(VideoKey::LocalScreen, stop);
            self.call.streams.insert(key, StreamConn { role: StreamRole::Send, info: None, server: None, handle: None, capture: None, connected: true, _task: None });
            self.set_self_stream(true);
            cx.emit(Changes { voice: true, ..Default::default() });
            cx.notify();
            return;
        }
        let st = cx.global::<UiSettings>().voice.clone();
        self.call.picking = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(async move { Capture::screen(st.share_cursor, st.share_fps) }).await;
            let _ = this.update(cx, |s, cx| {
                s.call.picking = false;
                match res {
                    Ok(cap) if s.voice.channel == Some(channel) => {
                        s.call.streams.insert(key.clone(), StreamConn { role: StreamRole::Send, info: None, server: None, handle: None, capture: Some(cap), connected: false, _task: None });
                        if let Some(c) = s.backend.client() {
                            c.stream_create(guild, channel, None);
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e == "cancelled" => {}
                    Err(e) => s.emit_error(format!("Screen share: {e}"), cx),
                }
                cx.emit(Changes { voice: true, ..Default::default() });
                cx.notify();
            });
        })
        .detach();
    }

    /// Share or withhold other apps' audio on our Go Live stream.
    pub fn toggle_stream_audio(&mut self, cx: &mut Context<Self>) {
        self.call.stream_audio_off = !self.call.stream_audio_off;
        let on = !self.call.stream_audio_off;
        for c in self.call.streams.values() {
            if c.role == StreamRole::Send
                && let Some(h) = &c.handle
            {
                h.set_stream_audio(on);
            }
        }
        cx.notify();
    }

    pub fn stop_share(&mut self, cx: &mut Context<Self>) {
        let me = self.me();
        if let Some(key) = self.call.sharing(me).cloned() {
            if let Some(c) = self.backend.client() {
                c.stream_delete(&key);
            }
            self.drop_stream(&key);
        }
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    pub fn watch_stream(&mut self, owner: Id, cx: &mut Context<Self>) {
        let Some(channel) = self.voice.channel else { return };
        let key = StreamKey { guild: self.voice.guild, channel, owner };
        if self.call.streams.contains_key(&key) {
            return;
        }
        self.call.streams.insert(key.clone(), StreamConn { role: StreamRole::Watch, info: None, server: None, handle: None, capture: None, connected: false, _task: None });
        if self.backend.is_demo() {
            let stop = demo_pump(self.call.board.clone(), VideoKey::Stream(owner.0), 1280, 720);
            self.call.demo.insert(VideoKey::Stream(owner.0), stop);
            if let Some(c) = self.call.streams.get_mut(&key) {
                c.connected = true;
            }
        } else if let Some(c) = self.backend.client() {
            c.stream_watch(&key);
        }
        self.call.focus = Some(VideoKey::Stream(owner.0));
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    pub fn stop_watching(&mut self, owner: Id, cx: &mut Context<Self>) {
        let keys: Vec<StreamKey> = self.call.streams.iter().filter(|(k, c)| k.owner == owner && c.role == StreamRole::Watch).map(|(k, _)| k.clone()).collect();
        for k in keys {
            if let Some(c) = self.backend.client() {
                c.stream_delete(&k);
            }
            self.drop_stream(&k);
        }
        if self.call.focus == Some(VideoKey::Stream(owner.0)) {
            self.call.focus = None;
        }
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    fn drop_stream(&mut self, key: &StreamKey) {
        let me = self.me();
        if let Some(c) = self.call.streams.remove(key) {
            let vk = if c.role == StreamRole::Send { VideoKey::LocalScreen } else { VideoKey::Stream(key.owner.0) };
            drop(c);
            self.call.stop_demo(vk);
            if key.owner == me {
                self.set_self_stream(false);
            }
        }
    }

    /// Demo store: mirror our LIVE badge.
    fn set_self_stream(&self, on: bool) {
        if !self.backend.is_demo() {
            return;
        }
        let mut s = self.backend.store().write();
        let me = s.me.id;
        for m in s.voice_states.values_mut() {
            if let Some(v) = m.get_mut(&me) {
                v.self_stream = on.then_some(true);
            }
        }
    }

    fn stream_event(&mut self, e: StreamEvent, cx: &mut Context<Self>) {
        match e {
            StreamEvent::Created(info) | StreamEvent::Updated(info) => {
                let key = info.key.clone();
                if let Some(c) = self.call.streams.get_mut(&key) {
                    // STREAM_UPDATE omits rtc_channel_id: keep the one we had.
                    let rtc_channel = info.rtc_channel_id.or(c.info.as_ref().and_then(|i| i.rtc_channel_id));
                    c.info = Some(StreamInfo { rtc_channel_id: rtc_channel, ..info });
                    self.try_connect_stream(&key, cx);
                }
            }
            StreamEvent::Server { key, endpoint, token } => {
                if let Some(c) = self.call.streams.get_mut(&key) {
                    match endpoint {
                        Some(ep) => {
                            // A new server (reallocation): reconnect.
                            if c.server.as_ref().is_some_and(|(e, t)| *e != ep || *t != token) {
                                c.handle = None;
                                c._task = None;
                                c.connected = false;
                            }
                            c.server = Some((ep, token));
                            self.try_connect_stream(&key, cx);
                        }
                        None => c.server = None,
                    }
                }
            }
            StreamEvent::Deleted { key, reason, .. } => {
                if self.call.streams.contains_key(&key) {
                    let mine = key.owner == self.me();
                    self.drop_stream(&key);
                    let msg = match reason.as_str() {
                        "user_requested" | "stream_ended" | "" => None,
                        "stream_full" => Some("the stream is full".to_owned()),
                        "unauthorized" => Some("not allowed to stream or watch here".to_owned()),
                        r => Some(r.replace('_', " ")),
                    };
                    if let Some(m) = msg {
                        self.emit_error(if mine { format!("Screen share ended: {m}") } else { format!("Stream ended: {m}") }, cx);
                    }
                }
            }
        }
    }

    fn try_connect_stream(&mut self, key: &StreamKey, cx: &mut Context<Self>) {
        let (user_id, session_id) = {
            let s = self.store();
            (s.me.id, s.session_id.clone().unwrap_or_default())
        };
        let cfg = cx.global::<UiSettings>().voice.to_config();
        let opts = cx.global::<UiSettings>().voice.share_options();
        let board = self.call.board.clone();
        let stream_audio = !self.call.stream_audio_off;
        let Some(c) = self.call.streams.get_mut(key) else { return };
        if c.handle.is_some() {
            return;
        }
        let (Some(info), Some((endpoint, token))) = (&c.info, &c.server) else { return };
        let Some(rtc_server_id) = info.rtc_server_id else { return };
        if session_id.is_empty() {
            return;
        }
        let sci = StreamConnectInfo { endpoint: endpoint.clone(), token: token.clone(), session_id, rtc_server_id, rtc_channel_id: info.rtc_channel_id, user_id, owner: key.owner };
        let (handle, rx) = corvid_voice::VoiceHandle::connect_stream(sci, c.role, cfg, board);
        if c.role == StreamRole::Send {
            handle.set_stream_audio(stream_audio);
            match c.capture.take() {
                Some(cap) => {
                    if let Err(e) = handle.start_video(cap, opts) {
                        log::warn!("screen share: {e}");
                    }
                }
                None => log::warn!("screen share: no capture for the stream"),
            }
        }
        let k2 = key.clone();
        c._task = Some(cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let k = k2.clone();
                if this.update(cx, |s, cx| s.stream_conn_event(&k, ev, cx)).is_err() {
                    break;
                }
            }
        }));
        c.handle = Some(handle);
    }

    fn stream_conn_event(&mut self, key: &StreamKey, ev: corvid_voice::VoiceEvent, cx: &mut Context<Self>) {
        use corvid_voice::VoiceEvent::*;
        match ev {
            Connected => {
                if let Some(c) = self.call.streams.get_mut(key) {
                    c.connected = true;
                }
            }
            Disconnected(why) => {
                let role = self.call.streams.get(key).map(|c| c.role);
                if role.is_some() {
                    if let Some(c) = self.backend.client() {
                        c.stream_delete(key);
                    }
                    self.drop_stream(key);
                    if !why.is_empty() {
                        self.emit_error(format!("Stream: {why}"), cx);
                    }
                }
            }
            LocalVideoEnded(why) => {
                // The portal session ended (window closed, revoked in the
                // compositor): stop the stream.
                self.stop_share(cx);
                if let Some(w) = why {
                    self.emit_error(format!("Screen share: {w}"), cx);
                }
            }
            Error(e) => self.emit_error(format!("Stream: {e}"), cx),
            _ => {}
        }
        cx.emit(Changes { voice: true, ..Default::default() });
        cx.notify();
    }

    /// Leaving voice ends camera, our stream and everything we watch.
    fn end_video(&mut self, _cx: &mut Context<Self>) {
        if let Some(h) = &self.voice.handle {
            h.stop_video();
        }
        let keys: Vec<StreamKey> = self.call.streams.keys().cloned().collect();
        for k in keys {
            if let Some(c) = self.backend.client() {
                c.stream_delete(&k);
            }
            self.drop_stream(&k);
        }
        let demo: Vec<VideoKey> = self.call.demo.keys().copied().collect();
        for k in demo {
            self.call.stop_demo(k);
        }
        self.call.board.remove_where(|_| true);
        self.call.open = false;
        self.call.focus = None;
    }

    /// Demo: cameras of people in our channel show a test pattern.
    fn demo_remote_video(&mut self, _cx: &mut Context<Self>) {
        let Some(ch) = self.voice.channel else { return };
        let cams: Vec<Id> = self.store().voice_members(ch).iter().filter(|v| v.self_video).map(|v| v.user_id).collect();
        for u in cams {
            self.voice.video.insert(u);
            let stop = demo_pump(self.call.board.clone(), VideoKey::Camera(u.0), 640, 360);
            self.call.demo.insert(VideoKey::Camera(u.0), stop);
        }
    }
}

// ---- DM calls: ringing, incoming popup, ring sound ---------------------------

/// Ringing state of DM / group DM calls. Who is rung lives in the store
/// (`Store::calls`); this is what the UI did about it.
#[derive(Default)]
pub struct RingUi {
    /// Incoming calls we declined or accepted (the popup stays hidden while
    /// Discord still lists us as rung).
    dismissed: HashSet<Id>,
    /// Incoming calls already announced (one notification per ring).
    announced: HashSet<Id>,
    /// We started a call here: ring the others once Discord has created it.
    pub(crate) pending: Option<Id>,
    pub(crate) _pending_task: Option<Task<()>>,
    /// The ring sound loop's stop flag, while it plays.
    sound: Option<Arc<AtomicBool>>,
}

impl Drop for RingUi {
    fn drop(&mut self) {
        if let Some(f) = &self.sound {
            f.store(true, Ordering::Relaxed);
        }
    }
}

/// How long to wait for Discord's CALL_CREATE before ringing anyway.
const RING_FALLBACK: Duration = Duration::from_secs(3);

impl Session {
    /// The incoming call to show (ringing us, not declined), if any.
    pub fn incoming_call(&self) -> Option<Id> {
        self.store().incoming_calls().into_iter().find(|c| !self.ring.dismissed.contains(c))
    }

    /// Who is calling in `channel`: the first participant who isn't us.
    pub fn caller(&self, channel: Id) -> Option<Id> {
        let s = self.store();
        let me = s.me.id;
        let mut inside: Vec<Id> = s.voice_members(channel).iter().map(|v| v.user_id).filter(|u| *u != me).collect();
        inside.sort();
        inside.first().copied()
    }

    /// Start the call in a DM / group DM (or join the one going on) and open
    /// the call view. A new call rings the others once Discord created it.
    pub fn start_call(&mut self, channel: Id, cx: &mut Context<Self>) {
        if self.nav.channel != Some(channel) {
            self.select_channel(channel, cx);
        }
        if self.voice.channel != Some(channel) {
            let existing = self.store().call(channel).is_some();
            self.join_voice(None, channel, cx);
            if !existing {
                self.ring.pending = Some(channel);
                self.ring._pending_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(RING_FALLBACK).await;
                    let _ = this.update(cx, |s, cx| {
                        if s.ring.pending == Some(channel) && s.voice.channel == Some(channel) {
                            s.ring.pending = None;
                            let b = s.backend.clone();
                            b.ring(cx, channel);
                        }
                    });
                }));
            }
        }
        self.show_call(true, cx);
    }

    /// Answer an incoming call: join it and open the call view.
    pub fn accept_call(&mut self, channel: Id, cx: &mut Context<Self>) {
        self.ring.dismissed.insert(channel);
        self.start_call(channel, cx);
        self.update_calls(cx);
        cx.emit(Changes { calls: true, voice: true, ..Default::default() });
        cx.notify();
    }

    /// Decline / ignore an incoming call: stop ringing us (Discord's
    /// stop-ringing with our id) and hide the popup.
    pub fn decline_call(&mut self, channel: Id, cx: &mut Context<Self>) {
        self.ring.dismissed.insert(channel);
        let me = self.me();
        let b = self.backend.clone();
        b.stop_ringing(cx, channel, vec![me]);
        self.update_calls(cx);
        cx.emit(Changes { calls: true, voice: true, ..Default::default() });
        cx.notify();
    }

    /// Ring recipients again (None = everyone not in the call).
    pub fn ring_again(&mut self, channel: Id, users: Option<Vec<Id>>, cx: &mut Context<Self>) {
        let b = self.backend.clone();
        b.ring_users(cx, channel, users);
    }

    /// After call / voice changes: forget stale dismissals, announce new
    /// incoming calls, start or stop the ring sound, ring for our new call.
    fn update_calls(&mut self, cx: &mut Context<Self>) {
        let incoming = self.store().incoming_calls();
        self.ring.dismissed.retain(|c| incoming.contains(c));
        self.ring.announced.retain(|c| incoming.contains(c));
        let fresh: Vec<Id> = incoming.iter().copied().filter(|c| !self.ring.dismissed.contains(c) && !self.ring.announced.contains(c)).collect();
        for c in fresh {
            self.ring.announced.insert(c);
            self.notify_call(c, cx);
        }
        let ringing_us = self.incoming_call().is_some();
        self.set_ring_sound(ringing_us, cx);
        if let Some(ch) = self.ring.pending {
            if self.voice.channel != Some(ch) {
                self.ring.pending = None;
                self.ring._pending_task = None;
            } else if let Some(empty) = { self.store().calls.get(&ch).map(|c| c.ringing.is_empty()) } {
                // The call exists. Discord may have rung already (ringing
                // listed); otherwise ring now.
                self.ring.pending = None;
                self.ring._pending_task = None;
                if empty {
                    let b = self.backend.clone();
                    b.ring(cx, ch);
                }
            }
        }
    }

    /// Desktop notification for an incoming call while the window is in the
    /// background.
    fn notify_call(&self, channel: Id, cx: &mut Context<Self>) {
        let st = cx.global::<UiSettings>();
        if !st.desktop_notifications || self.window_active {
            return;
        }
        let caller = self.caller(channel);
        let (title, body) = {
            let s = self.store();
            let Some(c) = s.channels.get(&channel) else { return };
            let who = caller.map(|u| s.display_name(None, u)).unwrap_or_else(|| s.channel_name(channel));
            if c.kind == ChannelKind::GroupDm {
                (s.channel_name(channel), format!("{who} is calling the group"))
            } else {
                (who, "Incoming call".to_owned())
            }
        };
        cx.show_system_notification(gpui::SystemNotification { tag: SharedString::from(format!("corvid-call:{channel}")), title: title.into(), body: body.into(), actions: vec![] });
    }

    /// The ring sound (the test chime every ~2 s on the output device) while
    /// a call rings us. Never in tests.
    fn set_ring_sound(&mut self, on: bool, cx: &App) {
        if on == self.ring.sound.is_some() {
            return;
        }
        if let Some(f) = self.ring.sound.take() {
            f.store(true, Ordering::Relaxed);
        }
        if !on || cfg!(test) || !cx.global::<UiSettings>().ring_sound {
            return;
        }
        let v = &cx.global::<UiSettings>().voice;
        let (device, volume) = (v.output_device.clone(), v.output_volume);
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let spawned = std::thread::Builder::new().name("corvid-ring".into()).spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                if let Err(e) = corvid_voice::mictest::play_test_tone(device.as_deref(), volume) {
                    log::info!("ring sound: {e}");
                    return;
                }
                for _ in 0..12 {
                    if s2.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        if spawned.is_ok() {
            self.ring.sound = Some(stop);
        }
    }
}
