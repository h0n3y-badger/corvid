//! The voice connection: gateway v8 websocket, UDP RTP transport, DAVE.
//! Runs on its own single-threaded tokio runtime (one per call). Audio
//! threads talk to it only through non-blocking queues.
// SPDX-License-Identifier: MIT

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use corvid_discord::model::VoiceConnectInfo;

use crate::VoiceEvent;
use crate::crypto::{
    self, Datagram, Mode, OPUS_PAYLOAD_TYPE, OPUS_SILENCE, RtpHeader, RtpHeaderV, TransportCipher,
};
use crate::netvideo::{self, MediaCfg, RtcpAction, RxAction, RxFrame, VideoCtl, VideoIo, VideoRxSet, VideoTx};
use crate::video::{EncodedFrame, VideoCodec};
use crate::dave::{Dave, E2eeState};
use crate::dsp::{FRAME, TxOut};
use crate::proto::{self, CloseAction, Incoming, Outgoing};
use crate::rx::{RxCtl, RxPacket};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Same browser identity the rest of corvid presents (docs/native.md).
pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";
const ORIGIN: &str = "https://discord.com";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESUMES: u32 = 5;
const KEEPALIVE_EVERY: Duration = Duration::from_secs(5);
const VIDEO_POLL: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub struct NetConfig {
    pub url: String,
    pub server_id: u64,
    pub user_id: u64,
    pub channel_id: u64,
    pub session_id: String,
    pub token: String,
    pub media: MediaCfg,
}

impl std::fmt::Debug for NetConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetConfig")
            .field("url", &self.url)
            .field("server_id", &self.server_id)
            .field("channel_id", &self.channel_id)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl NetConfig {
    pub fn from_info(info: &VoiceConnectInfo) -> Self {
        let host = info
            .endpoint
            .trim_start_matches("wss://")
            .trim_start_matches("https://")
            .trim_end_matches('/');
        Self {
            url: format!("wss://{host}/?v={}", proto::GATEWAY_VERSION),
            server_id: info.server_id.0,
            user_id: info.user_id.0,
            channel_id: info.channel_id.0,
            session_id: info.session_id.clone(),
            token: info.token.clone(),
            media: MediaCfg::default(),
        }
    }
}

pub struct NetIo {
    pub tx: mpsc::Receiver<TxOut>,
    pub rx: rtrb::Producer<RxPacket>,
    pub rx_ctl: std::sync::mpsc::Sender<RxCtl>,
    pub events: async_channel::Sender<VoiceEvent>,
    pub shutdown: oneshot::Receiver<()>,
    /// Current DAVE voice privacy code, for the UI.
    pub privacy_code: Arc<std::sync::Mutex<Option<String>>>,
    pub video: VideoIo,
}

/// Run the connection until shutdown or a fatal close; always ends with a
/// `Disconnected` event.
pub async fn run(cfg: NetConfig, mut io: NetIo) {
    let _ = io.events.try_send(VoiceEvent::Connecting);
    let reason = Session::new(cfg).run(&mut io).await;
    let _ = io.events.try_send(VoiceEvent::Disconnected(reason));
}

enum Exit {
    Shutdown,
    Closed(Option<u16>, String),
    Fatal(String),
}

struct Session {
    cfg: NetConfig,
    seq_ack: Option<u16>,
    hb_interval: Option<Duration>,
    hb_next: Instant,
    hb_pending: Option<(u64, Instant)>,
    hb_missed: u32,
    udp: Option<Arc<UdpSocket>>,
    mode: Option<Mode>,
    cipher: Option<TransportCipher>,
    ssrc: u32,
    rtp_seq: u16,
    rtp_ts: u32,
    nonce: u32,
    last_tx: Option<Instant>,
    speaking_sent: bool,
    dave: Dave,
    ssrc_users: HashMap<u32, u64>,
    live: bool,
    resumed_ok: bool,
    connected_reported: bool,
    e2ee_reported: Option<Option<u16>>,
    out_buf: Vec<u8>,
    tx_open: bool,
    // ---- video ----
    video_codec: Option<VideoCodec>,
    ready_streams: Vec<proto::StreamDesc>,
    vtx: Option<VideoTx>,
    /// Last start request, re-applied after (re)connects.
    video_ctl: Option<VideoCtl>,
    vrx: VideoRxSet,
    vtx_open: bool,
    vctl_open: bool,
    need_key_open: bool,
    rtcp_buf: Vec<u8>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn connect(url: &str) -> Result<Ws, String> {
    // corvid-voice brings rustls with ring; harmless if a provider is set.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut req = url
        .into_client_request()
        .map_err(|e| format!("bad voice endpoint: {e}"))?;
    let h = req.headers_mut();
    h.insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));
    h.insert(header::ORIGIN, HeaderValue::from_static(ORIGIN));
    match timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(req, None, true),
    )
    .await
    {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(format!("voice connect failed: {e}")),
        Err(_) => Err("voice connect timed out".into()),
    }
}

async fn recv_opt(udp: &Option<Arc<UdpSocket>>, buf: &mut [u8]) -> std::io::Result<usize> {
    match udp {
        Some(u) => u.recv(buf).await,
        None => std::future::pending().await,
    }
}

async fn ws_send(ws: &mut Ws, out: Outgoing) -> Result<(), Exit> {
    let msg = match &out {
        Outgoing::Json(v) => Message::text(v.to_string()),
        Outgoing::Binary(..) => Message::binary(out.binary_frame().expect("binary")),
    };
    ws.send(msg)
        .await
        .map_err(|e| Exit::Closed(None, format!("voice websocket send failed: {e}")))
}

impl Session {
    fn new(cfg: NetConfig) -> Self {
        let dave = Dave::new(cfg.user_id, cfg.media.dave_group.unwrap_or(cfg.channel_id));
        Self {
            cfg,
            seq_ack: None,
            hb_interval: None,
            hb_next: Instant::now(),
            hb_pending: None,
            hb_missed: 0,
            udp: None,
            mode: None,
            cipher: None,
            ssrc: 0,
            rtp_seq: rand::random(),
            rtp_ts: rand::random(),
            nonce: rand::random(),
            last_tx: None,
            speaking_sent: false,
            dave,
            ssrc_users: HashMap::new(),
            live: false,
            resumed_ok: false,
            connected_reported: false,
            e2ee_reported: None,
            out_buf: Vec::with_capacity(1500),
            tx_open: true,
            video_codec: None,
            ready_streams: vec![],
            vtx: None,
            video_ctl: None,
            vrx: VideoRxSet::default(),
            vtx_open: true,
            vctl_open: true,
            need_key_open: true,
            rtcp_buf: Vec::with_capacity(256),
        }
    }

    fn emit(io: &NetIo, ev: VoiceEvent) {
        let _ = io.events.try_send(ev);
    }

    async fn run(&mut self, io: &mut NetIo) -> String {
        let mut resumes = 0u32;
        let mut identify_retries = 0u32;
        loop {
            let resuming = self.cipher.is_some();
            let mut ws = match connect(&self.cfg.url).await {
                Ok(ws) => ws,
                Err(e) if resuming && resumes < MAX_RESUMES => {
                    resumes += 1;
                    log::info!("voice: {e}; resume attempt {resumes}");
                    if self.backoff(io, resumes).await {
                        return "disconnected".into();
                    }
                    continue;
                }
                Err(e) => return e,
            };
            let hello = if resuming {
                proto::resume(
                    self.cfg.server_id,
                    &self.cfg.session_id,
                    &self.cfg.token,
                    self.seq_ack,
                )
            } else {
                proto::identify(
                    self.cfg.server_id,
                    self.cfg.user_id,
                    &self.cfg.session_id,
                    &self.cfg.token,
                    davey::DAVE_PROTOCOL_VERSION,
                    &proto::IdentifyMedia {
                        video: self.cfg.media.video,
                        streams: self.cfg.media.streams.clone(),
                        channel_id: self.cfg.media.identify_channel,
                    },
                )
            };
            self.hb_interval = None;
            self.hb_pending = None;
            self.hb_missed = 0;
            self.resumed_ok = false;
            self.live = false;
            let exit = match ws_send(&mut ws, hello).await {
                Ok(()) => self.drive(&mut ws, io).await,
                Err(e) => e,
            };
            if self.resumed_ok {
                resumes = 0;
            }
            match exit {
                Exit::Shutdown => {
                    let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
                    return "disconnected".into();
                }
                Exit::Fatal(why) => {
                    let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
                    return why;
                }
                Exit::Closed(code, why) => {
                    let why = match code {
                        Some(c) if c >= 4000 => format!("{why} ({c}: {})", proto::close_reason(c)),
                        _ => why,
                    };
                    if proto::close_action(code) == CloseAction::Fatal {
                        return why;
                    }
                    if self.cipher.is_some() {
                        if resumes >= MAX_RESUMES {
                            return why;
                        }
                        resumes += 1;
                        log::info!("voice: {why}; resuming ({resumes})");
                    } else {
                        if identify_retries >= 1 {
                            return why;
                        }
                        identify_retries += 1;
                        log::info!("voice: {why}; retrying identify");
                    }
                    if self.backoff(io, resumes.max(1)).await {
                        return "disconnected".into();
                    }
                }
            }
        }
    }

    /// Sleep before a reconnect; true if shut down meanwhile.
    async fn backoff(&mut self, io: &mut NetIo, attempt: u32) -> bool {
        let d = Duration::from_millis(250 * u64::from(attempt.min(8)));
        tokio::select! {
            _ = &mut io.shutdown => true,
            _ = sleep(d) => false,
        }
    }

    async fn drive(&mut self, ws: &mut Ws, io: &mut NetIo) -> Exit {
        let mut buf = vec![0u8; 2048];
        let mut next_keepalive = Instant::now() + KEEPALIVE_EVERY;
        let mut next_video_poll = Instant::now() + VIDEO_POLL;
        loop {
            let video_timers = self.live && (!self.vrx.streams.is_empty() || self.vtx.is_some());
            let hb_at = self.hb_next;
            let udp = self.udp.clone();
            let can_rx = self.cipher.is_some();
            let res: Result<(), Exit> = tokio::select! {
                biased;
                _ = &mut io.shutdown => return Exit::Shutdown,
                msg = ws.next() => match msg {
                    None => Err(Exit::Closed(None, "voice websocket ended".into())),
                    Some(Err(e)) => Err(Exit::Closed(None, format!("voice websocket error: {e}"))),
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|f| u16::from(f.code));
                        Err(Exit::Closed(code, "voice server closed the connection".into()))
                    }
                    Some(Ok(Message::Text(t))) => match proto::decode_text(&t) {
                        Ok(frame) => self.handle(frame, ws, io).await,
                        Err(e) => { log::debug!("voice: {e}"); Ok(()) }
                    },
                    Some(Ok(Message::Binary(b))) => match proto::decode_binary(&b) {
                        Ok(frame) => self.handle(frame, ws, io).await,
                        Err(e) => { log::debug!("voice: {e}"); Ok(()) }
                    },
                    Some(Ok(_)) => Ok(()),
                },
                _ = sleep_until(hb_at), if self.hb_interval.is_some() => self.heartbeat(ws).await,
                r = recv_opt(&udp, &mut buf), if can_rx => {
                    match r {
                        Ok(n) => self.on_datagram(&buf[..n], ws, io).await,
                        Err(e) => { log::debug!("voice udp recv: {e}"); Ok(()) }
                    }
                }
                out = io.tx.recv(), if self.live && self.tx_open => match out {
                    Some(o) => self.on_tx(o, ws).await,
                    None => { self.tx_open = false; Ok(()) }
                },
                _ = sleep_until(next_keepalive), if self.live => {
                    next_keepalive = Instant::now() + KEEPALIVE_EVERY;
                    if let Some(u) = &self.udp {
                        let _ = u.send(&crypto::keepalive(self.ssrc)).await;
                    }
                    Ok(())
                }
                f = io.video.tx.recv(), if self.live && self.vtx_open => match f {
                    Some(f) => self.on_video_tx(f, io).await,
                    None => { self.vtx_open = false; Ok(()) }
                },
                c = io.video.ctl.recv(), if self.vctl_open => match c {
                    Some(c) => {
                        self.video_ctl = if c == VideoCtl::Stop { None } else { Some(c.clone()) };
                        if self.live { self.apply_video_ctl(c, ws, io).await } else { Ok(()) }
                    }
                    None => { self.vctl_open = false; Ok(()) }
                },
                k = io.video.need_key.recv(), if self.need_key_open => match k {
                    Some(ssrc) => {
                        if let Some(p) = self.vrx.decoder_needs_key(ssrc, self.ssrc, std::time::Instant::now()) {
                            self.send_rtcp(&p).await;
                        }
                        Ok(())
                    }
                    None => { self.need_key_open = false; Ok(()) }
                },
                _ = sleep_until(next_video_poll), if video_timers => {
                    next_video_poll = Instant::now() + VIDEO_POLL;
                    self.video_timers(ws, io).await
                }
            };
            if let Err(e) = res {
                return e;
            }
        }
    }

    async fn heartbeat(&mut self, ws: &mut Ws) -> Result<(), Exit> {
        let interval = self.hb_interval.unwrap_or(Duration::from_secs(5));
        self.hb_next = Instant::now() + interval;
        if self.hb_pending.is_some() {
            self.hb_missed += 1;
            if self.hb_missed >= 2 {
                return Err(Exit::Closed(
                    None,
                    "voice heartbeat not acknowledged".into(),
                ));
            }
        }
        let nonce = now_ms();
        self.hb_pending = Some((nonce, Instant::now()));
        ws_send(ws, proto::heartbeat(nonce, self.seq_ack)).await
    }

    async fn send_all(&mut self, ws: &mut Ws, outs: Vec<Outgoing>) -> Result<(), Exit> {
        for o in outs {
            ws_send(ws, o).await?;
        }
        Ok(())
    }

    fn report_e2ee(&mut self, io: &NetIo) {
        if !self.dave.take_state_changed() {
            return;
        }
        let now = match self.dave.state() {
            E2eeState::Off => Some(None),
            E2eeState::Active(v) => Some(Some(v)),
            E2eeState::Pending(_) => None,
        };
        if let Some(v) = now
            && self.e2ee_reported != Some(v)
        {
            self.e2ee_reported = Some(v);
            Self::emit(io, VoiceEvent::E2ee(v));
        }
        if let Ok(mut code) = io.privacy_code.lock() {
            *code = self.dave.privacy_code();
        }
    }

    async fn handle(
        &mut self,
        frame: proto::Frame,
        ws: &mut Ws,
        io: &mut NetIo,
    ) -> Result<(), Exit> {
        if let Some(seq) = frame.seq {
            self.seq_ack = Some(seq);
        }
        match frame.msg {
            Incoming::Hello {
                heartbeat_interval_ms,
            } => {
                let iv =
                    Duration::from_secs_f64((heartbeat_interval_ms / 1000.0).clamp(0.05, 60.0));
                self.hb_interval = Some(iv);
                self.hb_next = Instant::now() + iv;
            }
            Incoming::Ready(r) => {
                self.ssrc = r.ssrc;
                self.ready_streams = r.streams.clone();
                let mode = Mode::negotiate(&r.modes).ok_or_else(|| {
                    Exit::Fatal("voice server offers no supported encryption mode".into())
                })?;
                self.mode = Some(mode);
                let (addr, port) = self.udp_setup(&r.ip, r.port).await?;
                ws_send(
                    ws,
                    proto::select_protocol(&addr.to_string(), port, mode.as_str(), if self.cfg.media.video { &self.cfg.media.codecs } else { &[] }),
                )
                .await?;
            }
            Incoming::SessionDescription(sd) => {
                let mode = Mode::parse(&sd.mode).or(self.mode).ok_or_else(|| {
                    Exit::Fatal(format!("voice server chose unknown mode {}", sd.mode))
                })?;
                self.cipher = Some(
                    TransportCipher::new(mode, &sd.secret_key)
                        .map_err(|_| Exit::Fatal("bad voice secret key".into()))?,
                );
                let outs = self.dave.on_session_description(sd.dave_protocol_version);
                self.send_all(ws, outs).await?;
                self.live = true;
                self.set_video_codec(sd.video_codec.as_deref(), io);
                if self.cfg.media.video && self.cfg.media.sink_wants {
                    ws_send(ws, proto::media_sink_wants_all()).await?;
                }
                if let Some(ctl) = self.video_ctl.clone() {
                    self.apply_video_ctl(ctl, ws, io).await?;
                }
                if !self.connected_reported {
                    self.connected_reported = true;
                    Self::emit(io, VoiceEvent::Connected);
                }
                self.report_e2ee(io);
            }
            Incoming::Resumed => {
                self.live = true;
                self.resumed_ok = true;
                // Frames queued while reconnecting are stale: drop them rather
                // than burst old audio. op 5 is re-sent with the next frame.
                while io.tx.try_recv().is_ok() {}
                self.speaking_sent = false;
                log::info!("voice: resumed");
            }
            Incoming::Speaking {
                user_id,
                ssrc,
                speaking,
            } => {
                if let Some(user) = user_id {
                    self.ssrc_users.insert(ssrc, user);
                    let _ = io.rx_ctl.send(RxCtl::Map {
                        ssrc,
                        user,
                        speaking,
                    });
                }
            }
            Incoming::HeartbeatAck { nonce } => {
                if let Some((sent_nonce, at)) = self.hb_pending.take() {
                    if sent_nonce != nonce {
                        log::debug!("voice heartbeat ack nonce mismatch");
                    }
                    self.hb_missed = 0;
                    let rtt = at.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    Self::emit(io, VoiceEvent::Ping(rtt));
                }
            }
            Incoming::ClientsConnect(users) => self.dave.clients_connect(&users),
            Incoming::Video(v) => {
                if let Some(user) = v.user_id
                    && user != self.cfg.user_id
                {
                    let active = self.vrx.on_video(user, v.video_ssrc, &v.streams);
                    if v.audio_ssrc != 0 {
                        self.ssrc_users.insert(v.audio_ssrc, user);
                    }
                    Self::emit(io, VoiceEvent::Video { user: corvid_discord::model::Id(user), active });
                }
            }
            Incoming::SessionUpdate { video_codec } => self.set_video_codec(video_codec.as_deref(), io),
            Incoming::ClientDisconnect(user) => {
                self.dave.client_disconnect(user);
                if self.vrx.users.values().any(|u| *u == user) {
                    self.vrx.remove_user(user);
                    Self::emit(io, VoiceEvent::Video { user: corvid_discord::model::Id(user), active: false });
                }
                self.ssrc_users.retain(|_, u| *u != user);
                let _ = io.rx_ctl.send(RxCtl::RemoveUser(user));
            }
            Incoming::DavePrepareTransition {
                transition_id,
                protocol_version,
            } => {
                let outs = self
                    .dave
                    .on_prepare_transition(transition_id, protocol_version);
                self.send_all(ws, outs).await?;
            }
            Incoming::DaveExecuteTransition { transition_id } => {
                self.dave.on_execute_transition(transition_id)
            }
            Incoming::DavePrepareEpoch {
                epoch,
                protocol_version,
            } => {
                let outs = self.dave.on_prepare_epoch(epoch, protocol_version);
                self.send_all(ws, outs).await?;
            }
            Incoming::DaveExternalSender(data) => self.dave.on_external_sender(&data),
            Incoming::DaveProposals(p) => {
                let outs = self.dave.on_proposals(&p);
                self.send_all(ws, outs).await?;
            }
            Incoming::DaveAnnounceCommit {
                transition_id,
                commit,
            } => {
                let outs = self.dave.on_announce_commit(transition_id, &commit);
                self.send_all(ws, outs).await?;
            }
            Incoming::DaveWelcome {
                transition_id,
                welcome,
            } => {
                let outs = self.dave.on_welcome(transition_id, &welcome);
                self.send_all(ws, outs).await?;
            }
            Incoming::Other(_) => {}
        }
        if self.dave.take_key_changed() && self.vtx.is_some() {
            // Frames sealed with the old key are undecodable for whoever
            // just joined: restart the picture with the new key.
            log::info!("video: E2EE key changed, sending a keyframe");
            io.video.keyframe.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.report_e2ee(io);
        Ok(())
    }

    /// Bind UDP, connect to the media server and discover our external
    /// address (NAT) with up to 5 one-second tries.
    async fn udp_setup(&mut self, ip: &str, port: u16) -> Result<(IpAddr, u16), Exit> {
        let ip: IpAddr = ip
            .parse()
            .map_err(|_| Exit::Fatal(format!("bad voice server address {ip}")))?;
        let bind = if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let io_err = |e: std::io::Error| Exit::Fatal(format!("voice UDP: {e}"));
        let sock = UdpSocket::bind(bind).await.map_err(io_err)?;
        sock.connect((ip, port)).await.map_err(io_err)?;
        let req = crypto::ip_discovery_request(self.ssrc);
        let mut buf = [0u8; 256];
        for _ in 0..5 {
            sock.send(&req).await.map_err(io_err)?;
            if let Ok(Ok(n)) = timeout(Duration::from_secs(1), sock.recv(&mut buf)).await
                && let Some(found) = crypto::parse_ip_discovery(&buf[..n])
            {
                self.udp = Some(Arc::new(sock));
                return Ok(found);
            }
        }
        Err(Exit::Fatal(
            "voice UDP IP discovery got no answer (UDP blocked?)".into(),
        ))
    }

    async fn on_tx(&mut self, out: TxOut, ws: &mut Ws) -> Result<(), Exit> {
        match out {
            TxOut::Speaking(true) => Ok(()),
            TxOut::Speaking(false) => {
                if self.speaking_sent {
                    self.speaking_sent = false;
                    ws_send(ws, proto::speaking(self.ssrc, 0)).await?;
                }
                Ok(())
            }
            TxOut::Opus(pkt) => {
                if self.cipher.is_none() || self.udp.is_none() {
                    return Ok(());
                }
                let Some(payload) = self.dave.encrypt(&pkt).map(std::borrow::Cow::into_owned)
                else {
                    return Ok(()); // E2EE call without a key yet: hold audio back
                };
                if !self.speaking_sent && pkt != OPUS_SILENCE {
                    self.speaking_sent = true;
                    let flag = if self.cfg.media.send_only { proto::SPEAKING_SOUNDSHARE } else { proto::SPEAKING_MICROPHONE };
                    ws_send(ws, proto::speaking(self.ssrc, flag)).await?;
                }
                let now = Instant::now();
                let step = match self.last_tx {
                    // After a pause the timestamp follows wall time, so
                    // receivers see the gap instead of compressed speech.
                    Some(last) if now - last > Duration::from_millis(100) => {
                        let samples = (now - last).as_micros() as u64 * 48 / 1000;
                        (samples.div_ceil(FRAME as u64) * FRAME as u64) as u32
                    }
                    _ => FRAME as u32,
                };
                self.rtp_ts = self.rtp_ts.wrapping_add(step);
                self.rtp_seq = self.rtp_seq.wrapping_add(1);
                self.nonce = self.nonce.wrapping_add(1);
                self.last_tx = Some(now);
                let hdr = RtpHeader {
                    sequence: self.rtp_seq,
                    timestamp: self.rtp_ts,
                    ssrc: self.ssrc,
                };
                if let (Some(cipher), Some(udp)) = (self.cipher.as_ref(), self.udp.as_ref())
                    && cipher
                        .seal_rtp(&hdr, &payload, self.nonce, &mut self.out_buf)
                        .is_ok()
                {
                    let _ = udp.send(&self.out_buf).await;
                }
                Ok(())
            }
        }
    }

    async fn on_datagram(&mut self, pkt: &[u8], ws: &mut Ws, io: &mut NetIo) -> Result<(), Exit> {
        match crypto::classify(pkt) {
            Datagram::Rtp => {}
            Datagram::Rtcp => {
                self.on_rtcp(pkt, io).await;
                return Ok(());
            }
            Datagram::Other => return Ok(()),
        }
        let Some(cipher) = self.cipher.as_ref() else {
            return Ok(());
        };
        let Ok(rin) = cipher.open_rtp(pkt) else {
            return Ok(());
        };
        if rin.payload_type != OPUS_PAYLOAD_TYPE {
            if let Some((codec, is_rtx)) = VideoCodec::from_payload_type(rin.payload_type)
                && self.vtx.as_ref().is_none_or(|v| v.ssrc != rin.ssrc && v.rtx_ssrc != rin.ssrc)
            {
                let mut acts = vec![];
                self.vrx.on_rtp(&rin, codec, is_rtx, self.ssrc, std::time::Instant::now(), &mut acts);
                self.video_actions(acts, ws, io).await?;
            }
            return Ok(());
        }
        if rin.ssrc == self.ssrc || self.cfg.media.send_only {
            return Ok(());
        }
        let user = self.ssrc_users.get(&rin.ssrc).copied();
        let (frame, outs) = self.dave.decrypt(user, &rin.payload);
        if !outs.is_empty() {
            self.send_all(ws, outs).await?;
            self.report_e2ee(io);
        }
        if let Some(f) = frame
            && let Some(p) = RxPacket::new(rin.ssrc, rin.sequence, &f)
        {
            let _ = io.rx.push(p);
        }
        Ok(())
    }

    // ---- video ----------------------------------------------------------

    fn set_video_codec(&mut self, name: Option<&str>, io: &NetIo) {
        let Some(c) = name.and_then(VideoCodec::parse) else { return };
        if self.video_codec != Some(c) {
            log::info!("voice: video codec {}", c.name());
            self.video_codec = Some(c);
            io.video.codec.store(netvideo::codec_to_u8(Some(c)), std::sync::atomic::Ordering::Relaxed);
            io.video.keyframe.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    async fn apply_video_ctl(&mut self, ctl: VideoCtl, ws: &mut Ws, io: &mut NetIo) -> Result<(), Exit> {
        if ctl == VideoCtl::Stop {
            if self.vtx.take().is_some() {
                ws_send(ws, proto::video(self.ssrc, None)).await?;
            }
            return Ok(());
        }
        let Some(sd) = self.ready_streams.first().cloned() else {
            Self::emit(io, VoiceEvent::Error("the voice server offered no video stream slot".into()));
            return Ok(());
        };
        let Some(tx) = VideoTx::new(&sd, &ctl) else { return Ok(()) };
        if self.cfg.media.streams.contains(&"screen") {
            // Go Live connections announce themselves as (soundshare)
            // speaking before the stream goes active, like working senders.
            ws_send(ws, proto::speaking(self.ssrc, proto::SPEAKING_SOUNDSHARE)).await?;
        }
        ws_send(ws, proto::video(self.ssrc, Some(&tx.send))).await?;
        self.vtx = Some(tx);
        io.video.keyframe.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    async fn send_rtp_v(&mut self, h: &RtpHeaderV, payload: &[u8]) {
        self.nonce = self.nonce.wrapping_add(1);
        if let (Some(cipher), Some(udp)) = (self.cipher.as_ref(), self.udp.as_ref())
            && cipher.seal_rtp_ext(h, &crypto::video_ext(), payload, self.nonce, &mut self.out_buf).is_ok()
        {
            let _ = udp.send(&self.out_buf).await;
        }
    }

    async fn send_rtcp(&mut self, plain: &[u8]) {
        self.nonce = self.nonce.wrapping_add(1);
        if let (Some(cipher), Some(udp)) = (self.cipher.as_ref(), self.udp.as_ref())
            && cipher.seal_rtcp(plain, self.nonce, &mut self.rtcp_buf).is_ok()
        {
            let _ = udp.send(&self.rtcp_buf).await;
        }
    }

    async fn on_video_tx(&mut self, frame: EncodedFrame, io: &mut NetIo) -> Result<(), Exit> {
        // Every early return is counted (SendStats::drop_*), so the encoder's
        // periodic "video send" log shows why nothing reaches the wire.
        let drop = |io: &NetIo, f: fn(&mut netvideo::SendStats) -> &mut u64| -> u64 {
            io.video.stats.lock().map(|mut s| {
                let c = f(&mut s);
                *c += 1;
                *c
            })
            .unwrap_or(0)
        };
        let Some(codec) = self.video_codec else {
            drop(io, |s| &mut s.drop_codec);
            return Ok(());
        };
        if frame.codec != codec {
            drop(io, |s| &mut s.drop_codec);
            return Ok(());
        }
        if self.cipher.is_none() || self.udp.is_none() {
            drop(io, |s| &mut s.drop_transport);
            return Ok(());
        }
        let Some(sealed) = self.dave.encrypt_video(codec.dave(), &frame.data).map(std::borrow::Cow::into_owned) else {
            // E2EE call without a key yet: never send it in the clear.
            let n = drop(io, |s| &mut s.drop_e2ee);
            if n == 1 || n % 300 == 0 {
                log::warn!("video: {n} frame(s) held back, no E2EE key to send with: {}", self.dave.describe());
            }
            return Ok(());
        };
        let Some(vtx) = self.vtx.as_mut() else {
            let n = drop(io, |s| &mut s.drop_no_slot);
            if n == 1 {
                log::warn!("video: frames encoded but no video stream slot is open on this connection (ready streams: {})", self.ready_streams.len());
            }
            return Ok(());
        };
        let pkts = vtx.packetize(codec, &sealed, frame.rtp_ts);
        let n = pkts.len();
        let bytes: usize = pkts.iter().map(|(_, p)| p.len()).sum();
        for (i, (h, p)) in pkts.into_iter().enumerate() {
            self.send_rtp_v(&h, &p).await;
            if (i + 1) % netvideo::burst() == 0 && i + 1 < n {
                sleep(Duration::from_millis(1)).await;
            }
        }
        let lat = frame.captured.elapsed();
        if let Ok(mut s) = io.video.stats.lock() {
            s.frames += 1;
            s.packets += n as u64;
            s.bytes += bytes as u64;
            s.latency_last = lat;
            s.latency_max = s.latency_max.max(lat);
            s.latency_sum += lat;
        }
        Ok(())
    }

    async fn on_rtcp(&mut self, pkt: &[u8], io: &mut NetIo) {
        let Some(cipher) = self.cipher.as_ref() else { return };
        let acts = netvideo::on_rtcp(cipher, pkt, self.vtx.as_ref().map(|v| v.ssrc));
        for a in acts {
            match a {
                RtcpAction::Retransmit(lost) => {
                    let Some(vtx) = self.vtx.as_mut() else { continue };
                    let rtx = vtx.retransmit(&lost);
                    if let Ok(mut s) = io.video.stats.lock() {
                        s.retransmits += rtx.len() as u64;
                    }
                    for (h, p) in rtx {
                        self.send_rtp_v(&h, &p).await;
                    }
                }
                RtcpAction::Keyframe => {
                    if let Some(vtx) = self.vtx.as_mut()
                        && vtx.keyframe_request(std::time::Instant::now())
                    {
                        io.video.keyframe.store(true, std::sync::atomic::Ordering::Relaxed);
                        if let Ok(mut s) = io.video.stats.lock() {
                            s.keyframe_requests += 1;
                        }
                    }
                }
            }
        }
    }

    async fn video_actions(&mut self, acts: Vec<RxAction>, ws: &mut Ws, io: &mut NetIo) -> Result<(), Exit> {
        for a in acts {
            match a {
                RxAction::Rtcp(p) => self.send_rtcp(&p).await,
                RxAction::Frame { ssrc, codec, data } => {
                    let user = self.vrx.users.get(&ssrc).copied().or(self.cfg.media.default_sender);
                    let (plain, outs) = self.dave.decrypt_media(user, davey::MediaType::VIDEO, &data);
                    if !outs.is_empty() {
                        self.send_all(ws, outs).await?;
                        self.report_e2ee(io);
                    }
                    let Some(plain) = plain else { continue };
                    let now = std::time::Instant::now();
                    let (ok, pli) = self.vrx.gate(ssrc, &plain, self.ssrc, now);
                    if let Some(p) = pli {
                        self.send_rtcp(&p).await;
                    }
                    if !ok {
                        continue;
                    }
                    if let Some(rx) = &io.video.rx
                        && rx.try_send(RxFrame { ssrc, user, codec, data: plain }).is_err()
                        && let Some(p) = self.vrx.decoder_needs_key(ssrc, self.ssrc, now)
                    {
                        // Decoder backed up: the frame is gone, so is the reference chain.
                        self.send_rtcp(&p).await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn video_timers(&mut self, ws: &mut Ws, io: &mut NetIo) -> Result<(), Exit> {
        let now = std::time::Instant::now();
        let mut acts = vec![];
        self.vrx.poll(self.ssrc, now, &mut acts);
        self.video_actions(acts, ws, io).await?;
        if let Some(sr) = self.vtx.as_mut().and_then(|v| v.sender_report_due(now)) {
            self.send_rtcp(&sr).await;
        }
        Ok(())
    }
}
