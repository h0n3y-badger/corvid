//! corvid-voice: native voice calls. Voice gateway v8, UDP RTP with
//! aead_aes256_gcm_rtpsize / aead_xchacha20_poly1305_rtpsize, Opus,
//! DAVE end-to-end encryption, mic capture and playback through PipeWire.
//!
//! Video (camera and Go Live screen share) runs on the same connections:
//! see [`video`] for the pipeline and `netvideo` for the RTP side. A Go
//! Live stream is a second voice connection (`VoiceHandle::connect_stream`)
//! to the stream's RTC server, sending (owner) or receiving (viewer)
//! video only.
//!
//! # Design
//!
//! - `net`: the connection (websocket + UDP + DAVE) on a per-call
//!   current-thread tokio runtime. Identify/resume with `seq_ack`,
//!   heartbeat RTT -> [`VoiceEvent::Ping`], IP discovery, AES-256-GCM
//!   preferred over XChaCha20-Poly1305, speaking (op 5), UDP keepalives.
//! - `dave`: DAVE on `davey` 0.2, following libdave's session manager:
//!   key packages, external sender, proposals -> commit/welcome,
//!   prepare/execute transitions, epoch reinit, downgrade to transport-only
//!   and back, decrypt-failure recovery (op 31 + rejoin). Outgoing audio in
//!   an E2EE call is held back until we have a key (never sent with
//!   transport encryption only); unencrypted incoming audio is accepted
//!   only while the call is transport-only or for 10 s after an upgrade.
//! - `dsp` (mic thread): 10 ms Pulse reads -> gain -> RNNoise -> VAD
//!   (dBFS threshold, 300 ms hangover, one frame of pre-roll) or PTT ->
//!   Opus 64 kbit/s VoIP, 20 ms, in-band FEC. Mute/deafen sends five
//!   silence frames, speaking 0, and releases the mic.
//! - `rx` (playback thread): per-SSRC jitter buffer (2-6 frames,
//!   adaptive) with FEC/PLC, Opus decode, per-user volume, soft-clipped
//!   mix, speaking detection from decoded audio (on at once, off after
//!   200 ms), 40 ms Pulse output buffer.
//!
//! Measured (release, PipeWire 1.6 via pipewire-pulse): mic -> encoded
//! packet <= 25 ms worst case (<= 5 ms source buffering + 20 ms frame +
//! 0.3 ms processing), plus 10 ms RNNoise and 6.5 ms Opus algorithmic
//! delay in the signal; received packet -> speaker output 65-75 ms
//! including jitter-buffer priming.
//!
//! # Why not songbird
//!
//! songbird 0.6.1 (driver + receive) was evaluated first. It pins
//! `davey` 0.1 (0.2 fixed nonce reuse on key re-install, welcome/commit
//! validation, transition handling), enables passthrough permanently after
//! a transport-only -> E2EE upgrade, sends heartbeats/resume without
//! `seq_ack`, exposes neither heartbeat RTT nor E2EE state, and feeds the
//! mic through its mixer/symphonia input path (no VAD/mute control at the
//! packet level, extra buffering). The driver here reuses the same
//! building blocks songbird does (`davey`, `discortp`, RustCrypto AEADs,
//! libopus) without those limits.
// SPDX-License-Identifier: MIT


mod audio;
mod crypto;
mod dave;
mod dsp;
pub mod mictest;
mod net;
#[cfg(test)]
mod net_tests;
mod netvideo;
mod proto;
mod rx;
mod soundshare;
pub mod video;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use corvid_discord::model::{Id, VoiceConnectInfo};

use crate::netvideo::{MediaCfg, VideoCtl, VideoIo, VideoIoPeer};
use crate::rx::RxCtl;
use crate::video::pipeline::{self, EncoderLink};
use crate::video::source::FrameSlot;

pub use crate::mictest::{MicTest, MicTestEvent};
pub use crate::netvideo::SendStats;
pub use crate::video::capture::{CameraDevice, Capture, CaptureKind, cameras};
pub use crate::video::pipeline::VideoOptions;
pub use crate::video::{FrameBoard, VideoCodec, VideoFrame, VideoKey};

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceConfig {
    /// Device names as `devices()` returns them; None = system default.
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// 0.0..=2.0, 1.0 = unchanged.
    pub input_gain: f32,
    pub output_volume: f32,
    /// Voice activity threshold in dBFS (Discord's slider: -100..0), used
    /// when not push-to-talk.
    pub vad_threshold_db: f32,
    pub push_to_talk: bool,
    /// Noise suppression (RNNoise-class) on the mic.
    pub noise_suppression: bool,
    pub echo_cancellation: bool,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            input_gain: 1.0,
            output_volume: 1.0,
            vad_threshold_db: -50.0,
            push_to_talk: false,
            noise_suppression: true,
            echo_cancellation: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VoiceEvent {
    Connecting,
    /// Transport + DAVE ready; audio flows.
    Connected,
    /// Ended (by us, by the server, or a fatal error).
    Disconnected(String),
    Speaking {
        user: Id,
        speaking: bool,
    },
    /// We are transmitting (VAD/PTT open).
    SelfSpeaking(bool),
    /// Round trip to the voice server, ms.
    Ping(u32),
    /// DAVE: E2EE active for this call (protocol version), or None if the
    /// call fell back to transport encryption only.
    E2ee(Option<u16>),
    /// A user's video (camera on a voice connection, the stream on a
    /// viewer connection) started or stopped.
    Video {
        user: Id,
        active: bool,
    },
    /// Our own video ended without us asking (source closed, portal
    /// revoked); the reason is shown.
    LocalVideoEnded(Option<String>),
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioDevice {
    pub name: String,
    pub description: String,
    pub is_default: bool,
}

/// State shared with the audio threads (atomics only).
#[derive(Default)]
pub(crate) struct Shared {
    pub muted: AtomicBool,
    pub deaf: AtomicBool,
    pub ptt: AtomicBool,
    pub stop: AtomicBool,
    /// Go Live: stop sending stream audio (soundshare) without ending it.
    pub stream_audio_off: AtomicBool,
}

/// Which threads a connection runs besides the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Threads {
    pub mic: bool,
    pub speakers: bool,
    /// Go Live sender: capture other apps' playback as stream audio.
    pub soundshare: bool,
}

/// A Go Live stream's voice server, from STREAM_CREATE +
/// STREAM_SERVER_UPDATE.
#[derive(Clone, PartialEq, Eq)]
pub struct StreamConnectInfo {
    /// Without scheme.
    pub endpoint: String,
    pub token: String,
    /// Our main gateway session id.
    pub session_id: String,
    pub rtc_server_id: Id,
    pub rtc_channel_id: Option<Id>,
    pub user_id: Id,
    /// Who streams (us when sending).
    pub owner: Id,
}

impl std::fmt::Debug for StreamConnectInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamConnectInfo").field("endpoint", &self.endpoint).field("rtc_server_id", &self.rtc_server_id).field("owner", &self.owner).finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamRole {
    /// We stream (screen share): video out only.
    Send,
    /// We watch `owner`'s stream: video (and stream audio) in.
    Watch,
}

/// Our running video sender (camera or screen).
struct LocalVideo {
    stop: Arc<AtomicBool>,
    _capture: Option<Capture>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for LocalVideo {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            // The encoder checks `stop` at least every 100 ms.
            let _ = t.join();
        }
    }
}

/// A running voice (or stream) connection. Dropping it disconnects.
///
/// Threads: `corvid-voice-net` (tokio current-thread runtime: voice
/// gateway, UDP, DAVE), `corvid-voice-mic` (capture -> RNNoise -> VAD ->
/// Opus) and `corvid-voice-out` (jitter buffers -> decode -> mix ->
/// speakers), plus `corvid-video-dec` (received video) and, while we send
/// video, `corvid-video-enc`. They exchange data only through queues and
/// atomics; the audio threads block on nothing but their device.
pub struct VoiceHandle {
    shared: Arc<Shared>,
    cap_ctl: std::sync::mpsc::Sender<VoiceConfig>,
    rx_ctl: std::sync::mpsc::Sender<RxCtl>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    config: Mutex<VoiceConfig>,
    privacy_code: Arc<Mutex<Option<String>>>,
    video: VideoIoPeer,
    board: Arc<FrameBoard>,
    local: Mutex<Option<LocalVideo>>,
    local_key: VideoKey,
    events: async_channel::Sender<VoiceEvent>,
}

/// Frames queued between the mic thread and the network (64 x 20 ms).
const TX_QUEUE: usize = 64;
/// Received packets queued for the playback thread.
const RX_QUEUE: usize = 256;
/// Received video frames queued for the decoder.
const VIDEO_RX_QUEUE: usize = 16;

impl VoiceHandle {
    /// Connect using the info from `Event::VoiceServer`. Receives everyone's
    /// camera video; `start_video` sends ours.
    pub fn connect(info: VoiceConnectInfo, config: VoiceConfig) -> (VoiceHandle, async_channel::Receiver<VoiceEvent>) {
        Self::connect_with_board(info, config, FrameBoard::new())
    }

    /// Same, decoding video into a board the caller shares with other
    /// connections (the UI reads one board for the whole call).
    pub fn connect_with_board(info: VoiceConnectInfo, config: VoiceConfig, board: Arc<FrameBoard>) -> (VoiceHandle, async_channel::Receiver<VoiceEvent>) {
        let mut cfg = net::NetConfig::from_info(&info);
        cfg.media = MediaCfg { video: true, streams: vec!["video"], sink_wants: true, ..Default::default() };
        Self::connect_inner(cfg, config, board, Threads { mic: true, speakers: true, soundshare: false }, VideoKey::LocalCamera, Box::new(|u| u.map(VideoKey::Camera)))
    }

    /// Open a Go Live stream connection (second voice connection to the
    /// stream's RTC server).
    pub fn connect_stream(info: StreamConnectInfo, role: StreamRole, config: VoiceConfig, board: Arc<FrameBoard>) -> (VoiceHandle, async_channel::Receiver<VoiceEvent>) {
        let host = info.endpoint.trim_start_matches("wss://").trim_start_matches("https://").trim_end_matches('/');
        let owner = info.owner.0;
        let cfg = net::NetConfig {
            url: format!("wss://{host}/?v={}", proto::GATEWAY_VERSION),
            server_id: info.rtc_server_id.0,
            user_id: info.user_id.0,
            channel_id: info.rtc_channel_id.map(|c| c.0).unwrap_or(info.rtc_server_id.0),
            session_id: info.session_id.clone(),
            token: info.token.clone(),
            media: MediaCfg {
                video: true,
                streams: if role == StreamRole::Send { vec!["screen"] } else { vec![] },
                identify_channel: info.rtc_channel_id.map(|c| c.0),
                // docs.discord.food: a stream's MLS group id is its media
                // session id, rtc_server_id - 1.
                dave_group: Some(info.rtc_server_id.0.saturating_sub(1)),
                default_sender: (role == StreamRole::Watch).then_some(owner),
                codecs: vec![],
                sink_wants: role == StreamRole::Watch,
                send_only: role == StreamRole::Send,
            },
        };
        let threads = Threads { mic: false, speakers: role == StreamRole::Watch, soundshare: role == StreamRole::Send };
        Self::connect_inner(cfg, config, board, threads, VideoKey::LocalScreen, Box::new(move |_| Some(VideoKey::Stream(owner))))
    }

    pub(crate) fn connect_inner(
        mut net_cfg: net::NetConfig,
        config: VoiceConfig,
        board: Arc<FrameBoard>,
        threads: Threads,
        local_key: VideoKey,
        board_key: Box<dyn Fn(Option<u64>) -> Option<VideoKey> + Send>,
    ) -> (VoiceHandle, async_channel::Receiver<VoiceEvent>) {
        let (ev_tx, ev_rx) = async_channel::unbounded();
        let shared = Arc::new(Shared::default());
        let (tx_send, tx_recv) = tokio::sync::mpsc::channel(TX_QUEUE);
        let (prod, cons) = rtrb::RingBuffer::new(RX_QUEUE);
        let (rx_ctl, rx_ctl_rx) = std::sync::mpsc::channel();
        let (cap_ctl, cap_ctl_rx) = std::sync::mpsc::channel();
        let (sd_tx, sd_rx) = tokio::sync::oneshot::channel();
        let privacy_code = Arc::new(Mutex::new(None));

        let (vrx_tx, vrx_rx) = std::sync::mpsc::sync_channel(VIDEO_RX_QUEUE);
        let (video_io, video_peer) = VideoIo::new(net_cfg.media.video.then_some(vrx_tx));
        if net_cfg.media.video
            && let Err(e) = pipeline::spawn_decoder(vrx_rx, video_peer.need_key.clone(), board.clone(), board_key)
        {
            let _ = ev_tx.try_send(VoiceEvent::Error(format!("video decoder thread: {e}")));
        }

        let io = net::NetIo { tx: tx_recv, rx: prod, rx_ctl: rx_ctl.clone(), events: ev_tx.clone(), shutdown: sd_rx, privacy_code: privacy_code.clone(), video: video_io };
        let ev = ev_tx.clone();
        let spawned = std::thread::Builder::new().name("corvid-voice-net".into()).spawn(move || {
            if net_cfg.media.video && net_cfg.media.codecs.is_empty() {
                net_cfg.media.codecs = pipeline::offered_codecs();
            }
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(net::run(net_cfg, io)),
                Err(e) => {
                    let _ = ev.try_send(VoiceEvent::Disconnected(format!("voice runtime: {e}")));
                }
            }
        });
        if let Err(e) = spawned {
            let _ = ev_tx.try_send(VoiceEvent::Disconnected(format!("voice thread: {e}")));
        }
        if threads.soundshare
            && let Err(e) = soundshare::spawn(shared.clone(), tx_send.clone(), ev_tx.clone())
        {
            let _ = ev_tx.try_send(VoiceEvent::Error(format!("stream audio thread: {e}")));
        }
        if threads.mic
            && let Err(e) = audio::spawn_capture(shared.clone(), cap_ctl_rx, config.clone(), tx_send, ev_tx.clone())
        {
            let _ = ev_tx.try_send(VoiceEvent::Error(format!("mic thread: {e}")));
        }
        if threads.speakers {
            let out = config.output_device.clone();
            if let Err(e) = audio::spawn_playback(shared.clone(), rx_ctl_rx, out, config.output_volume, cons, ev_tx.clone()) {
                let _ = ev_tx.try_send(VoiceEvent::Error(format!("playback thread: {e}")));
            }
        }
        let handle = VoiceHandle {
            shared,
            cap_ctl,
            rx_ctl,
            shutdown: Some(sd_tx),
            config: Mutex::new(config),
            privacy_code,
            video: video_peer,
            board,
            local: Mutex::new(None),
            local_key,
            events: ev_tx,
        };
        (handle, ev_rx)
    }

    /// Stop transmitting (five silence frames + speaking off are sent and
    /// the mic is released). The caller should also send the main gateway
    /// voice state with `self_mute`.
    pub fn set_mute(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    /// Go Live sender: share (default) or withhold other apps' audio.
    pub fn set_stream_audio(&self, on: bool) {
        self.shared.stream_audio_off.store(!on, Ordering::Relaxed);
    }

    /// No audio output, and (like Discord) no transmission either. The
    /// caller must also send the main gateway voice state with `self_deaf`
    /// (and `self_mute`) so others see it.
    pub fn set_deaf(&self, deaf: bool) {
        self.shared.deaf.store(deaf, Ordering::Relaxed);
    }

    /// Push-to-talk key state.
    pub fn set_ptt(&self, pressed: bool) {
        self.shared.ptt.store(pressed, Ordering::Relaxed);
    }

    /// Per-user output volume, 0.0..=2.0.
    pub fn set_user_volume(&self, user: Id, volume: f32) {
        let _ = self.rx_ctl.send(RxCtl::UserVolume(user.0, volume));
    }

    /// Apply new settings live (device switches reopen the stream).
    pub fn set_config(&self, config: VoiceConfig) {
        let mut cur = self.config.lock().unwrap_or_else(|e| e.into_inner());
        if config.output_device != cur.output_device {
            let _ = self.rx_ctl.send(RxCtl::Device(config.output_device.clone()));
        }
        if config.output_volume != cur.output_volume {
            let _ = self.rx_ctl.send(RxCtl::OutputVolume(config.output_volume));
        }
        let _ = self.cap_ctl.send(config.clone());
        *cur = config;
    }

    /// DAVE voice privacy code of the current epoch (the 30-digit code
    /// Discord shows to compare out of band), once E2EE is active.
    pub fn privacy_code(&self) -> Option<String> {
        self.privacy_code.lock().ok().and_then(|c| c.clone())
    }

    /// Decoded video from others (and our self view), for the UI.
    pub fn frames(&self) -> Arc<FrameBoard> {
        self.board.clone()
    }

    /// Start sending video from a capture (camera on a voice connection,
    /// screen on a `StreamRole::Send` connection). Replaces what we sent.
    pub fn start_video(&self, capture: Capture, opts: VideoOptions) -> Result<(), String> {
        self.start_video_slot(capture.slot(), Some(capture), opts)
    }

    /// Same, from any frame slot (tests, synthetic sources).
    pub fn start_video_slot(&self, slot: Arc<FrameSlot>, capture: Option<Capture>, opts: VideoOptions) -> Result<(), String> {
        self.stop_video();
        let stop = Arc::new(AtomicBool::new(false));
        let ev = self.events.clone();
        let link = EncoderLink { tx: self.video.tx.clone(), keyframe: self.video.keyframe.clone(), codec: self.video.codec.clone(), stats: self.video.stats.clone() };
        let thread = pipeline::spawn_encoder(slot, opts, link, Some((self.board.clone(), self.local_key)), stop.clone(), Box::new(move |why| {
            let _ = ev.try_send(VoiceEvent::LocalVideoEnded(why));
        }))
        .map_err(|e| format!("video encoder thread: {e}"))?;
        let (w, h) = opts.nominal_size();
        let _ = self.video.ctl.send(VideoCtl::Start { width: w, height: h, fps: opts.fps, max_bitrate: opts.bitrate_for(w, h) });
        *self.local.lock().unwrap_or_else(|e| e.into_inner()) = Some(LocalVideo { stop, _capture: capture, thread: Some(thread) });
        Ok(())
    }

    /// Stop sending video (op 12 with no streams).
    pub fn stop_video(&self) {
        let old = self.local.lock().unwrap_or_else(|e| e.into_inner()).take();
        if old.is_some() {
            let _ = self.video.ctl.send(VideoCtl::Stop);
        }
        drop(old);
    }

    pub fn is_sending_video(&self) -> bool {
        self.local.lock().map(|l| l.is_some()).unwrap_or(false)
    }

    /// Encoder/sender statistics (frames, bitrate, capture->wire latency).
    pub fn send_stats(&self) -> SendStats {
        self.video.stats.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn disconnect(self) {
        drop(self);
    }
}

impl Drop for VoiceHandle {
    fn drop(&mut self) {
        self.stop_video();
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(sd) = self.shutdown.take() {
            let _ = sd.send(());
        }
    }
}

/// (inputs, outputs).
pub fn devices() -> (Vec<AudioDevice>, Vec<AudioDevice>) {
    audio::list_devices().unwrap_or_else(|e| {
        log::warn!("audio devices: {e}");
        (vec![], vec![])
    })
}

#[cfg(test)]
impl VoiceHandle {
    pub(crate) fn connect_test(cfg: net::NetConfig, config: VoiceConfig, audio: bool) -> (VoiceHandle, async_channel::Receiver<VoiceEvent>) {
        Self::connect_inner(cfg, config, FrameBoard::new(), Threads { mic: audio, speakers: audio, soundshare: false }, VideoKey::LocalCamera, Box::new(|u| u.map(VideoKey::Camera)))
    }
}
