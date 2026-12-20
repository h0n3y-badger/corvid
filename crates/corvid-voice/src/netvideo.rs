//! Video on a voice connection (net task side): sending (DAVE -> RTP with
//! header extension, retransmission history, RTX on NACK, keyframe on
//! PLI/FIR, sender reports) and receiving (RTX unwrap, frame assembly,
//! NACK/PLI, DAVE decrypt, hand-off to the decoder thread).
// SPDX-License-Identifier: MIT

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::crypto::{RtpHeaderV, RtpIn, TransportCipher};
use crate::proto::{StreamDesc, VideoCodecDesc, VideoSend};
use crate::video::assemble::{Assembler, Out};
use crate::video::rtcp::{self, Rtcp};
use crate::video::{EncodedFrame, MAX_PAYLOAD, VideoCodec};

/// Packets kept for retransmission (~2 s at 6 Mbit/s).
const HISTORY: usize = 1400;
const SR_EVERY: Duration = Duration::from_secs(2);
const KEYFRAME_MIN_GAP: Duration = Duration::from_millis(300);
/// Pace big frames: yield after this many packets.
const BURST: usize = 48;

/// Per-connection video settings (identify / select_protocol).
#[derive(Debug, Clone, Default)]
pub struct MediaCfg {
    /// Identify with `video: true` and offer video codecs.
    pub video: bool,
    /// Stream offers by type ("video" camera, "screen" Go Live).
    pub streams: Vec<&'static str>,
    /// rtc_channel_id for stream connections.
    pub identify_channel: Option<u64>,
    /// DAVE MLS group id (default: the channel id).
    pub dave_group: Option<u64>,
    /// Viewer connections: the stream owner, for video SSRCs the server
    /// never mapped with op 12.
    pub default_sender: Option<u64>,
    pub codecs: Vec<VideoCodecDesc>,
    /// Send op 15 `{"any": 100}` after connecting (receive all video).
    pub sink_wants: bool,
    /// Go Live sender: nothing on this connection is ours to play, so
    /// incoming media is ignored (never decrypted).
    pub send_only: bool,
}

/// Start/stop sending video on this connection.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoCtl {
    Start { width: u32, height: u32, fps: u32, max_bitrate: u32 },
    Stop,
}

/// A complete received frame, DAVE-decrypted, for the decoder thread.
pub struct RxFrame {
    pub ssrc: u32,
    pub user: Option<u64>,
    pub codec: VideoCodec,
    pub data: Vec<u8>,
}

/// Encoder/net statistics for the UI and measurements.
#[derive(Debug, Clone, Default)]
pub struct SendStats {
    pub frames: u64,
    pub packets: u64,
    pub bytes: u64,
    pub retransmits: u64,
    pub keyframe_requests: u64,
    /// Capture -> last packet on the wire, last frame / max seen.
    pub latency_last: Duration,
    pub latency_max: Duration,
    pub latency_sum: Duration,
    pub encoder: String,
    pub encode_time_sum: Duration,
    pub width: u32,
    pub height: u32,
    /// Encoded frames the net task dropped instead of sending, by reason.
    pub drop_codec: u64,
    pub drop_transport: u64,
    pub drop_e2ee: u64,
    pub drop_no_slot: u64,
}

/// The net task's end of the video plumbing.
pub struct VideoIo {
    pub tx: mpsc::Receiver<EncodedFrame>,
    pub ctl: mpsc::UnboundedReceiver<VideoCtl>,
    pub keyframe: Arc<AtomicBool>,
    /// Negotiated send codec for the encoder: 0 none, 1 H264, 2 AV1.
    pub codec: Arc<AtomicU8>,
    pub rx: Option<std::sync::mpsc::SyncSender<RxFrame>>,
    pub need_key: mpsc::UnboundedReceiver<u32>,
    pub stats: Arc<Mutex<SendStats>>,
}

/// The other ends (kept by the handle / encoder / decoder threads).
pub struct VideoIoPeer {
    pub tx: mpsc::Sender<EncodedFrame>,
    pub ctl: mpsc::UnboundedSender<VideoCtl>,
    pub keyframe: Arc<AtomicBool>,
    pub codec: Arc<AtomicU8>,
    pub need_key: mpsc::UnboundedSender<u32>,
    pub stats: Arc<Mutex<SendStats>>,
}

impl VideoIo {
    pub fn new(rx: Option<std::sync::mpsc::SyncSender<RxFrame>>) -> (VideoIo, VideoIoPeer) {
        let (tx_s, tx_r) = mpsc::channel(8);
        let (ctl_s, ctl_r) = mpsc::unbounded_channel();
        let (nk_s, nk_r) = mpsc::unbounded_channel();
        let keyframe = Arc::new(AtomicBool::new(false));
        let codec = Arc::new(AtomicU8::new(0));
        let stats = Arc::new(Mutex::new(SendStats::default()));
        (
            VideoIo { tx: tx_r, ctl: ctl_r, keyframe: keyframe.clone(), codec: codec.clone(), rx, need_key: nk_r, stats: stats.clone() },
            VideoIoPeer { tx: tx_s, ctl: ctl_s, keyframe, codec, need_key: nk_s, stats },
        )
    }
}

pub fn codec_to_u8(c: Option<VideoCodec>) -> u8 {
    match c {
        None => 0,
        Some(VideoCodec::H264) => 1,
        Some(VideoCodec::Av1) => 2,
    }
}

pub fn codec_from_u8(v: u8) -> Option<VideoCodec> {
    match v {
        1 => Some(VideoCodec::H264),
        2 => Some(VideoCodec::Av1),
        _ => None,
    }
}

struct Sent {
    seq: u16,
    ts: u32,
    marker: bool,
    pt: u8,
    payload: Vec<u8>,
}

/// Sending side state (exists while we send video).
pub struct VideoTx {
    pub ssrc: u32,
    pub rtx_ssrc: u32,
    pub send: VideoSend,
    seq: u16,
    rtx_seq: u16,
    history: VecDeque<Sent>,
    packets: u32,
    octets: u32,
    last_ts: u32,
    last_ts_at: Instant,
    last_sr: Instant,
    last_key_req: Option<Instant>,
}

impl VideoTx {
    pub fn new(stream: &StreamDesc, ctl: &VideoCtl) -> Option<Self> {
        let VideoCtl::Start { width, height, fps, max_bitrate } = *ctl else { return None };
        if stream.ssrc == 0 {
            return None;
        }
        let kind = if stream.kind.is_empty() { "video".to_owned() } else { stream.kind.clone() };
        Some(Self {
            ssrc: stream.ssrc,
            rtx_ssrc: stream.rtx_ssrc,
            send: VideoSend { kind, ssrc: stream.ssrc, rtx_ssrc: stream.rtx_ssrc, max_bitrate, max_framerate: fps, width, height },
            seq: rand::random(),
            rtx_seq: rand::random(),
            history: VecDeque::with_capacity(HISTORY),
            packets: 0,
            octets: 0,
            last_ts: 0,
            last_ts_at: Instant::now(),
            last_sr: Instant::now(),
            last_key_req: None,
        })
    }

    /// Packetize an (already DAVE-encrypted) frame into RTP packets.
    pub fn packetize(&mut self, codec: VideoCodec, frame: &[u8], ts: u32) -> Vec<(RtpHeaderV, Vec<u8>)> {
        let payloads = codec.packetize(frame, MAX_PAYLOAD);
        let n = payloads.len();
        let mut out = Vec::with_capacity(n);
        for (i, p) in payloads.into_iter().enumerate() {
            self.seq = self.seq.wrapping_add(1);
            let h = RtpHeaderV { payload_type: codec.payload_type(), marker: i + 1 == n, sequence: self.seq, timestamp: ts, ssrc: self.ssrc };
            if self.history.len() >= HISTORY {
                self.history.pop_front();
            }
            self.history.push_back(Sent { seq: self.seq, ts, marker: h.marker, pt: codec.rtx_payload_type(), payload: p.clone() });
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add(p.len() as u32);
            out.push((h, p));
        }
        self.last_ts = ts;
        self.last_ts_at = Instant::now();
        out
    }

    /// RTX packets (RFC 4588) for NACKed sequence numbers we still have.
    pub fn retransmit(&mut self, lost: &[u16]) -> Vec<(RtpHeaderV, Vec<u8>)> {
        let Some(first) = self.history.front().map(|s| s.seq) else { return vec![] };
        let mut out = vec![];
        for &s in lost {
            let idx = s.wrapping_sub(first) as usize;
            let Some(p) = self.history.get(idx).filter(|p| p.seq == s) else { continue };
            self.rtx_seq = self.rtx_seq.wrapping_add(1);
            let mut payload = Vec::with_capacity(p.payload.len() + 2);
            payload.extend_from_slice(&p.seq.to_be_bytes());
            payload.extend_from_slice(&p.payload);
            let (ssrc, pt) = if self.rtx_ssrc != 0 { (self.rtx_ssrc, p.pt) } else { (self.ssrc, p.pt - 1) };
            let payload = if self.rtx_ssrc != 0 { payload } else { p.payload.clone() };
            out.push((RtpHeaderV { payload_type: pt, marker: p.marker, sequence: if self.rtx_ssrc != 0 { self.rtx_seq } else { p.seq }, timestamp: p.ts, ssrc }, payload));
        }
        out
    }

    /// PLI/FIR: true if the encoder should make a keyframe now.
    pub fn keyframe_request(&mut self, now: Instant) -> bool {
        if self.last_key_req.is_some_and(|t| now - t < KEYFRAME_MIN_GAP) {
            return false;
        }
        self.last_key_req = Some(now);
        true
    }

    pub fn sender_report_due(&mut self, now: Instant) -> Option<Vec<u8>> {
        if now - self.last_sr < SR_EVERY || self.packets == 0 {
            return None;
        }
        self.last_sr = now;
        let elapsed = (now - self.last_ts_at).as_micros() as u64 * 90 / 1000;
        Some(rtcp::sender_report(self.ssrc, rtcp::ntp_now(), self.last_ts.wrapping_add(elapsed as u32), self.packets, self.octets))
    }
}

/// Receiving side for one remote video SSRC.
pub struct VideoRx {
    pub asm: Assembler,
    pub codec: VideoCodec,
}

/// What a received RTP packet should do.
pub enum RxAction {
    /// Complete frame (still DAVE-encrypted) from `ssrc`.
    Frame { ssrc: u32, codec: VideoCodec, data: Vec<u8> },
    Rtcp(Vec<u8>),
}

/// Receive-side bookkeeping for all remote video.
#[derive(Default)]
pub struct VideoRxSet {
    pub streams: HashMap<u32, VideoRx>,
    /// RTX SSRC -> media SSRC.
    pub rtx: HashMap<u32, u32>,
    /// Video SSRC -> user.
    pub users: HashMap<u32, u64>,
}

impl VideoRxSet {
    /// op 12 from the server. Returns (user, active) if it changed.
    pub fn on_video(&mut self, user: u64, video_ssrc: u32, streams: &[StreamDesc]) -> bool {
        let had: Vec<u32> = self.users.iter().filter(|(_, u)| **u == user).map(|(s, _)| *s).collect();
        for s in &had {
            self.users.remove(s);
            self.streams.remove(s);
            self.rtx.retain(|_, m| m != s);
        }
        let mut active = false;
        let mut ssrcs: Vec<(u32, u32)> = streams.iter().filter(|s| s.ssrc != 0 && s.active).map(|s| (s.ssrc, s.rtx_ssrc)).collect();
        if ssrcs.is_empty() && video_ssrc != 0 {
            ssrcs.push((video_ssrc, streams.iter().find(|s| s.ssrc == video_ssrc).map(|s| s.rtx_ssrc).unwrap_or(0)));
        }
        for (v, r) in ssrcs {
            self.users.insert(v, user);
            if r != 0 {
                self.rtx.insert(r, v);
            }
            active = true;
        }
        active
    }

    pub fn remove_user(&mut self, user: u64) {
        let gone: Vec<u32> = self.users.iter().filter(|(_, u)| **u == user).map(|(s, _)| *s).collect();
        for s in gone {
            self.users.remove(&s);
            self.streams.remove(&s);
            self.rtx.retain(|_, m| *m != s);
        }
    }

    /// Handle a transport-decrypted video/RTX packet.
    pub fn on_rtp(&mut self, rin: &RtpIn, codec: VideoCodec, is_rtx: bool, our_ssrc: u32, now: Instant, out: &mut Vec<RxAction>) {
        let (ssrc, seq, payload) = if is_rtx {
            if rin.payload.len() < 2 {
                return;
            }
            let media = self.rtx.get(&rin.ssrc).copied().unwrap_or(rin.ssrc);
            (media, u16::from_be_bytes([rin.payload[0], rin.payload[1]]), &rin.payload[2..])
        } else {
            (rin.ssrc, rin.sequence, &rin.payload[..])
        };
        let rx = self.streams.entry(ssrc).or_insert_with(|| VideoRx { asm: Assembler::new(), codec });
        if rx.codec != codec {
            rx.codec = codec;
            rx.asm = Assembler::new();
        }
        let mut res = vec![];
        rx.asm.push(seq, rin.timestamp, rin.marker, payload, now, &mut res);
        Self::actions(ssrc, rx, res, our_ssrc, out);
    }

    fn actions(ssrc: u32, rx: &mut VideoRx, res: Vec<Out>, our_ssrc: u32, out: &mut Vec<RxAction>) {
        for o in res {
            match o {
                Out::Frame { payloads, .. } => match rx.codec.depacketize(&payloads) {
                    Some(data) => out.push(RxAction::Frame { ssrc, codec: rx.codec, data }),
                    None => {
                        let mut r2 = vec![];
                        rx.asm.request_keyframe(Instant::now(), &mut r2);
                        for o in r2 {
                            if o == Out::Pli {
                                out.push(RxAction::Rtcp(rtcp::pli(our_ssrc, ssrc)));
                            }
                        }
                    }
                },
                Out::Nack(lost) => out.push(RxAction::Rtcp(rtcp::nack(our_ssrc, ssrc, &lost))),
                Out::Pli => out.push(RxAction::Rtcp(rtcp::pli(our_ssrc, ssrc))),
            }
        }
    }

    /// Timers (NACK retries, give-up -> PLI); call every ~20 ms.
    pub fn poll(&mut self, our_ssrc: u32, now: Instant, out: &mut Vec<RxAction>) {
        for (ssrc, rx) in self.streams.iter_mut() {
            let mut res = vec![];
            rx.asm.poll(now, &mut res);
            Self::actions(*ssrc, rx, res, our_ssrc, out);
        }
    }

    /// A decrypted frame arrived: drop delta frames while waiting for a
    /// keyframe. Returns whether to decode it (and PLI to send if any).
    pub fn gate(&mut self, ssrc: u32, data: &[u8], our_ssrc: u32, now: Instant) -> (bool, Option<Vec<u8>>) {
        let Some(rx) = self.streams.get_mut(&ssrc) else { return (false, None) };
        if !rx.asm.need_keyframe {
            return (true, None);
        }
        if rx.codec.is_keyframe(data) {
            rx.asm.need_keyframe = false;
            return (true, None);
        }
        let mut res = vec![];
        rx.asm.request_keyframe(now, &mut res);
        (false, res.contains(&Out::Pli).then(|| rtcp::pli(our_ssrc, ssrc)))
    }

    /// The decoder (or the hand-off) failed for `ssrc`: PLI.
    pub fn decoder_needs_key(&mut self, ssrc: u32, our_ssrc: u32, now: Instant) -> Option<Vec<u8>> {
        let rx = self.streams.get_mut(&ssrc)?;
        let mut res = vec![];
        rx.asm.request_keyframe(now, &mut res);
        res.contains(&Out::Pli).then(|| rtcp::pli(our_ssrc, ssrc))
    }
}

/// Decrypted RTCP -> what the sender must do.
pub enum RtcpAction {
    Retransmit(Vec<u16>),
    Keyframe,
}

pub fn on_rtcp(cipher: &TransportCipher, pkt: &[u8], our_video_ssrc: Option<u32>) -> Vec<RtcpAction> {
    let Ok(plain) = cipher.open_rtcp(pkt) else { return vec![] };
    let mut out = vec![];
    for r in rtcp::parse(&plain) {
        match r {
            Rtcp::Nack { media, lost, .. } if Some(media) == our_video_ssrc || our_video_ssrc.is_some() && media == 0 => out.push(RtcpAction::Retransmit(lost)),
            Rtcp::Pli { media, .. } if Some(media) == our_video_ssrc || our_video_ssrc.is_some() && media == 0 => out.push(RtcpAction::Keyframe),
            Rtcp::Fir { media, .. } if our_video_ssrc.is_some_and(|s| media.contains(&s)) => out.push(RtcpAction::Keyframe),
            _ => {}
        }
    }
    out
}

pub fn burst() -> usize {
    BURST
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_rtx_and_sr() {
        let sd = StreamDesc { kind: "video".into(), ssrc: 10, rtx_ssrc: 11, ..Default::default() };
        let mut tx = VideoTx::new(&sd, &VideoCtl::Start { width: 1280, height: 720, fps: 30, max_bitrate: 2_000_000 }).unwrap();
        let frame: Vec<u8> = [0, 0, 0, 1, 0x65].into_iter().chain((0..3000u32).map(|i| (i % 251) as u8 | 1)).collect();
        let pkts = tx.packetize(VideoCodec::H264, &frame, 9000);
        assert_eq!(pkts.len(), 3);
        assert!(pkts[2].0.marker && !pkts[0].0.marker);
        let lost = [pkts[1].0.sequence, pkts[1].0.sequence.wrapping_add(500)];
        let rtx = tx.retransmit(&lost);
        assert_eq!(rtx.len(), 1, "unknown seq ignored");
        let (h, p) = &rtx[0];
        assert_eq!((h.ssrc, h.payload_type, h.timestamp), (11, 104, 9000));
        assert_eq!(&p[..2], &pkts[1].0.sequence.to_be_bytes());
        assert_eq!(&p[2..], &pkts[1].1[..]);
        let now = Instant::now();
        assert!(tx.keyframe_request(now));
        assert!(!tx.keyframe_request(now + Duration::from_millis(10)));
        assert!(tx.sender_report_due(now + Duration::from_secs(3)).is_some());
    }

    #[test]
    fn rx_set_maps_rtx_and_users() {
        let mut set = VideoRxSet::default();
        let streams = vec![StreamDesc { ssrc: 20, rtx_ssrc: 21, active: true, ..Default::default() }];
        assert!(set.on_video(5, 20, &streams));
        assert_eq!(set.rtx.get(&21), Some(&20));
        assert!(!set.on_video(5, 0, &[]));
        assert!(set.users.is_empty() && set.rtx.is_empty());
    }
}
