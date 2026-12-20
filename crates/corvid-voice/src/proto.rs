//! Voice gateway v8 wire format: JSON opcodes, binary DAVE frames, close
//! codes. Pure data, no I/O.
// SPDX-License-Identifier: MIT

use serde::Deserialize;
use serde_json::{Value, json};

pub const GATEWAY_VERSION: u8 = 8;

pub mod op {
    pub const IDENTIFY: u8 = 0;
    pub const SELECT_PROTOCOL: u8 = 1;
    pub const READY: u8 = 2;
    pub const HEARTBEAT: u8 = 3;
    pub const SESSION_DESCRIPTION: u8 = 4;
    pub const SPEAKING: u8 = 5;
    pub const HEARTBEAT_ACK: u8 = 6;
    pub const RESUME: u8 = 7;
    pub const HELLO: u8 = 8;
    pub const RESUMED: u8 = 9;
    pub const CLIENTS_CONNECT: u8 = 11;
    pub const VIDEO: u8 = 12;
    pub const CLIENT_DISCONNECT: u8 = 13;
    pub const SESSION_UPDATE: u8 = 14;
    pub const MEDIA_SINK_WANTS: u8 = 15;
    pub const DAVE_PREPARE_TRANSITION: u8 = 21;
    pub const DAVE_EXECUTE_TRANSITION: u8 = 22;
    pub const DAVE_TRANSITION_READY: u8 = 23;
    pub const DAVE_PREPARE_EPOCH: u8 = 24;
    pub const DAVE_MLS_EXTERNAL_SENDER: u8 = 25;
    pub const DAVE_MLS_KEY_PACKAGE: u8 = 26;
    pub const DAVE_MLS_PROPOSALS: u8 = 27;
    pub const DAVE_MLS_COMMIT_WELCOME: u8 = 28;
    pub const DAVE_MLS_ANNOUNCE_COMMIT_TRANSITION: u8 = 29;
    pub const DAVE_MLS_WELCOME: u8 = 30;
    pub const DAVE_MLS_INVALID_COMMIT_WELCOME: u8 = 31;
}

/// Speaking flags (op 5).
pub const SPEAKING_MICROPHONE: u32 = 1;
/// Go Live stream audio (what the official clients flag stream connections with).
pub const SPEAKING_SOUNDSHARE: u32 = 2;

pub const MODE_AES256_GCM: &str = "aead_aes256_gcm_rtpsize";
pub const MODE_XCHACHA20: &str = "aead_xchacha20_poly1305_rtpsize";

/// A message the client sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Outgoing {
    Json(Value),
    /// `[opcode][payload]`.
    Binary(u8, Vec<u8>),
}

impl Outgoing {
    pub fn json(op: u8, d: Value) -> Self {
        Outgoing::Json(json!({ "op": op, "d": d }))
    }

    pub fn binary_frame(&self) -> Option<Vec<u8>> {
        match self {
            Outgoing::Binary(op, payload) => {
                let mut v = Vec::with_capacity(1 + payload.len());
                v.push(*op);
                v.extend_from_slice(payload);
                Some(v)
            }
            Outgoing::Json(_) => None,
        }
    }
}

/// Identify (op 0). `server_id` is the guild id, or the channel id for
/// DM/group calls.
pub fn identify(
    server_id: u64,
    user_id: u64,
    session_id: &str,
    token: &str,
    max_dave: u16,
    media: &IdentifyMedia,
) -> Outgoing {
    let mut d = json!({
        "server_id": server_id.to_string(),
        "user_id": user_id.to_string(),
        "session_id": session_id,
        "token": token,
        "video": media.video,
        "max_dave_protocol_version": max_dave,
    });
    if media.video {
        d["streams"] = Value::Array(
            media
                .streams
                .iter()
                .map(|t| json!({ "type": t, "rid": "100", "quality": 100 }))
                .collect(),
        );
    }
    if let Some(c) = media.channel_id {
        d["channel_id"] = json!(c.to_string());
    }
    Outgoing::json(op::IDENTIFY, d)
}

/// Video-related identify fields.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IdentifyMedia {
    pub video: bool,
    /// Stream offers by type: "video" (camera) or "screen" (Go Live).
    pub streams: Vec<&'static str>,
    /// Sent for stream connections (rtc_channel_id); v9 requires it.
    pub channel_id: Option<u64>,
}

pub fn resume(server_id: u64, session_id: &str, token: &str, seq_ack: Option<u16>) -> Outgoing {
    let mut d = json!({
        "server_id": server_id.to_string(),
        "session_id": session_id,
        "token": token,
    });
    if let Some(seq) = seq_ack {
        d["seq_ack"] = json!(seq);
    }
    Outgoing::json(op::RESUME, d)
}

pub fn select_protocol(address: &str, port: u16, mode: &str, video: &[VideoCodecDesc]) -> Outgoing {
    let mut codecs = vec![json!({ "name": "opus", "type": "audio", "priority": 1000, "payload_type": 120 })];
    for (i, c) in video.iter().enumerate() {
        codecs.push(json!({
            "name": c.codec.name(),
            "type": "video",
            "priority": 1000 * (i + 1),
            "payload_type": c.codec.payload_type(),
            "rtx_payload_type": c.codec.rtx_payload_type(),
            "encode": c.encode,
            "decode": c.decode,
        }));
    }
    Outgoing::json(
        op::SELECT_PROTOCOL,
        json!({
            "protocol": "udp",
            "data": { "address": address, "port": port, "mode": mode },
            "codecs": codecs,
        }),
    )
}

/// A video codec we offer, in preference order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoCodecDesc {
    pub codec: crate::video::VideoCodec,
    pub encode: bool,
    pub decode: bool,
}

/// Our sending stream for op 12 (None = stop video).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoSend {
    pub kind: String,
    pub ssrc: u32,
    pub rtx_ssrc: u32,
    pub max_bitrate: u32,
    pub max_framerate: u32,
    pub width: u32,
    pub height: u32,
}

/// op 12: announce (or clear, with `None`) the video we send.
pub fn video(audio_ssrc: u32, send: Option<&VideoSend>) -> Outgoing {
    let d = match send {
        Some(s) => json!({
            "audio_ssrc": audio_ssrc,
            "video_ssrc": s.ssrc,
            "rtx_ssrc": s.rtx_ssrc,
            "streams": [{
                "type": s.kind,
                "rid": "100",
                "ssrc": s.ssrc,
                "active": true,
                "quality": 100,
                "rtx_ssrc": s.rtx_ssrc,
                "max_bitrate": s.max_bitrate,
                "max_framerate": s.max_framerate,
                "max_resolution": { "type": "fixed", "width": s.width, "height": s.height },
            }],
        }),
        None => json!({ "audio_ssrc": audio_ssrc, "video_ssrc": 0, "rtx_ssrc": 0, "streams": [] }),
    };
    Outgoing::json(op::VIDEO, d)
}

/// op 15: receive every video at full quality.
pub fn media_sink_wants_all() -> Outgoing {
    Outgoing::json(op::MEDIA_SINK_WANTS, json!({ "any": 100 }))
}

/// Heartbeat (op 3). v8 carries the last sequence number seen so the
/// server can replay missed messages on resume.
pub fn heartbeat(nonce: u64, seq_ack: Option<u16>) -> Outgoing {
    let mut d = json!({ "t": nonce });
    if let Some(seq) = seq_ack {
        d["seq_ack"] = json!(seq);
    }
    Outgoing::json(op::HEARTBEAT, d)
}

pub fn speaking(ssrc: u32, flags: u32) -> Outgoing {
    Outgoing::json(
        op::SPEAKING,
        json!({ "speaking": flags, "delay": 0, "ssrc": ssrc }),
    )
}

pub fn dave_transition_ready(transition_id: u16) -> Outgoing {
    Outgoing::json(
        op::DAVE_TRANSITION_READY,
        json!({ "transition_id": transition_id }),
    )
}

pub fn dave_invalid_commit_welcome(transition_id: u16) -> Outgoing {
    Outgoing::json(
        op::DAVE_MLS_INVALID_COMMIT_WELCOME,
        json!({ "transition_id": transition_id }),
    )
}

/// A message from the voice server.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Hello {
        heartbeat_interval_ms: f64,
    },
    Ready(Ready),
    SessionDescription(SessionDescription),
    Speaking {
        user_id: Option<u64>,
        ssrc: u32,
        speaking: u32,
    },
    HeartbeatAck {
        nonce: u64,
    },
    Resumed,
    ClientsConnect(Vec<u64>),
    ClientDisconnect(u64),
    /// op 12: a user's video SSRCs (video_ssrc 0 = stopped).
    Video(VideoInfo),
    /// op 14: the server switched codecs.
    SessionUpdate {
        video_codec: Option<String>,
    },
    DavePrepareTransition {
        transition_id: u16,
        protocol_version: u16,
    },
    DaveExecuteTransition {
        transition_id: u16,
    },
    DavePrepareEpoch {
        epoch: u64,
        protocol_version: u16,
    },
    DaveExternalSender(Vec<u8>),
    /// Raw op 27 payload: `[operation_type][proposals]`.
    DaveProposals(Vec<u8>),
    DaveAnnounceCommit {
        transition_id: u16,
        commit: Vec<u8>,
    },
    DaveWelcome {
        transition_id: u16,
        welcome: Vec<u8>,
    },
    Other(u8),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Ready {
    pub ssrc: u32,
    pub ip: String,
    pub port: u16,
    #[serde(default)]
    pub modes: Vec<String>,
    #[serde(default)]
    pub streams: Vec<StreamDesc>,
}

/// A video stream slot (Ready: ours; op 12: someone else's).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct StreamDesc {
    #[serde(rename = "type")]
    pub kind: String,
    pub ssrc: u32,
    pub rtx_ssrc: u32,
    pub rid: String,
    pub quality: u32,
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoInfo {
    pub user_id: Option<u64>,
    pub audio_ssrc: u32,
    pub video_ssrc: u32,
    pub streams: Vec<StreamDesc>,
}

#[derive(Clone, PartialEq, Deserialize)]
pub struct SessionDescription {
    pub mode: String,
    pub secret_key: Vec<u8>,
    #[serde(default)]
    pub dave_protocol_version: u16,
    #[serde(default)]
    pub video_codec: Option<String>,
}

impl std::fmt::Debug for SessionDescription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionDescription")
            .field("mode", &self.mode)
            .field("secret_key", &"<redacted>")
            .field("dave_protocol_version", &self.dave_protocol_version)
            .field("video_codec", &self.video_codec)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub seq: Option<u16>,
    pub msg: Incoming,
}

#[derive(Debug)]
pub enum DecodeError {
    Json(String),
    Short,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Json(e) => write!(f, "bad voice gateway JSON: {e}"),
            DecodeError::Short => write!(f, "truncated binary voice gateway frame"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[derive(Deserialize)]
struct RawText {
    op: u8,
    #[serde(default)]
    d: Value,
    #[serde(default)]
    seq: Option<u16>,
}

fn id(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn field<T: for<'de> Deserialize<'de>>(d: &Value, name: &str) -> Result<T, DecodeError> {
    serde_json::from_value(d.get(name).cloned().unwrap_or(Value::Null))
        .map_err(|e| DecodeError::Json(format!("{name}: {e}")))
}

pub fn decode_text(text: &str) -> Result<Frame, DecodeError> {
    let raw: RawText = serde_json::from_str(text).map_err(|e| DecodeError::Json(e.to_string()))?;
    let d = &raw.d;
    let msg = match raw.op {
        op::HELLO => Incoming::Hello {
            heartbeat_interval_ms: field(d, "heartbeat_interval")?,
        },
        op::READY => Incoming::Ready(
            serde_json::from_value(d.clone()).map_err(|e| DecodeError::Json(e.to_string()))?,
        ),
        op::SESSION_DESCRIPTION => Incoming::SessionDescription(
            serde_json::from_value(d.clone()).map_err(|e| DecodeError::Json(e.to_string()))?,
        ),
        op::SPEAKING => Incoming::Speaking {
            user_id: d.get("user_id").and_then(id),
            ssrc: field(d, "ssrc")?,
            speaking: d.get("speaking").and_then(Value::as_u64).unwrap_or(0) as u32,
        },
        op::HEARTBEAT_ACK => {
            // v8: {"t": nonce}; older servers echoed the bare nonce.
            let nonce = d
                .get("t")
                .and_then(Value::as_u64)
                .or_else(|| d.as_u64())
                .unwrap_or(0);
            Incoming::HeartbeatAck { nonce }
        }
        op::RESUMED => Incoming::Resumed,
        op::CLIENTS_CONNECT => Incoming::ClientsConnect(
            d.get("user_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(id).collect())
                .unwrap_or_default(),
        ),
        op::CLIENT_DISCONNECT => match d.get("user_id").and_then(id) {
            Some(u) => Incoming::ClientDisconnect(u),
            None => Incoming::Other(raw.op),
        },
        op::VIDEO => Incoming::Video(VideoInfo {
            user_id: d.get("user_id").and_then(id),
            audio_ssrc: d.get("audio_ssrc").and_then(Value::as_u64).unwrap_or(0) as u32,
            video_ssrc: d.get("video_ssrc").and_then(Value::as_u64).unwrap_or(0) as u32,
            streams: d
                .get("streams")
                .and_then(|s| serde_json::from_value(s.clone()).ok())
                .unwrap_or_default(),
        }),
        op::SESSION_UPDATE => Incoming::SessionUpdate {
            video_codec: d.get("video_codec").and_then(Value::as_str).map(str::to_owned),
        },
        op::DAVE_PREPARE_TRANSITION => Incoming::DavePrepareTransition {
            transition_id: field(d, "transition_id")?,
            protocol_version: field(d, "protocol_version")?,
        },
        op::DAVE_EXECUTE_TRANSITION => Incoming::DaveExecuteTransition {
            transition_id: field(d, "transition_id")?,
        },
        op::DAVE_PREPARE_EPOCH => Incoming::DavePrepareEpoch {
            epoch: field(d, "epoch")?,
            protocol_version: field(d, "protocol_version")?,
        },
        other => Incoming::Other(other),
    };
    Ok(Frame { seq: raw.seq, msg })
}

/// Server binary frames: `[seq u16 BE][opcode u8][payload]`.
pub fn decode_binary(data: &[u8]) -> Result<Frame, DecodeError> {
    if data.len() < 3 {
        return Err(DecodeError::Short);
    }
    let seq = u16::from_be_bytes([data[0], data[1]]);
    let opcode = data[2];
    let p = &data[3..];
    let tid = |p: &[u8]| -> Result<(u16, Vec<u8>), DecodeError> {
        if p.len() < 2 {
            return Err(DecodeError::Short);
        }
        Ok((u16::from_be_bytes([p[0], p[1]]), p[2..].to_vec()))
    };
    let msg = match opcode {
        op::DAVE_MLS_EXTERNAL_SENDER => Incoming::DaveExternalSender(p.to_vec()),
        op::DAVE_MLS_PROPOSALS => {
            if p.is_empty() {
                return Err(DecodeError::Short);
            }
            Incoming::DaveProposals(p.to_vec())
        }
        op::DAVE_MLS_ANNOUNCE_COMMIT_TRANSITION => {
            let (transition_id, commit) = tid(p)?;
            Incoming::DaveAnnounceCommit {
                transition_id,
                commit,
            }
        }
        op::DAVE_MLS_WELCOME => {
            let (transition_id, welcome) = tid(p)?;
            Incoming::DaveWelcome {
                transition_id,
                welcome,
            }
        }
        other => Incoming::Other(other),
    };
    Ok(Frame {
        seq: Some(seq),
        msg,
    })
}

/// What to do when the voice websocket closes with `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Reconnect and resume (op 7) the same session.
    Resume,
    /// The session is over; the caller must rejoin through the main gateway.
    Fatal,
}

pub fn close_action(code: Option<u16>) -> CloseAction {
    match code {
        // No close frame, normal/abnormal transport closes, server crash,
        // session timeout: try to resume.
        None | Some(1000..=1015) | Some(4015) => CloseAction::Resume,
        // 4006 session invalid, 4009 timeout, 4014 kicked/moved/channel
        // gone, 4011/4012/4016 negotiation, 4004 auth, 4017 DAVE required,
        // 4021/4022 rate limited / call terminated, ...
        Some(_) => CloseAction::Fatal,
    }
}

pub fn close_reason(code: u16) -> &'static str {
    match code {
        4001 => "unknown opcode",
        4002 => "failed to decode payload",
        4003 => "not authenticated",
        4004 => "authentication failed",
        4005 => "already authenticated",
        4006 => "session no longer valid",
        4009 => "session timeout",
        4011 => "server not found",
        4012 => "unknown protocol",
        4014 => "disconnected (kicked, moved or channel deleted)",
        4015 => "voice server crashed",
        4016 => "unknown encryption mode",
        4017 => "end-to-end encryption (DAVE) required",
        4020 => "bad request",
        4021 => "rate limited",
        4022 => "call terminated",
        _ => "closed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_shape() {
        let Outgoing::Json(v) = identify(1, 2, "sess", "tok", 1, &IdentifyMedia::default()) else {
            panic!()
        };
        assert_eq!(v["d"]["video"], false);
        assert!(v["d"].get("streams").is_none());
        assert_eq!(v["op"], 0);
        assert_eq!(v["d"]["server_id"], "1");
        assert_eq!(v["d"]["user_id"], "2");
        assert_eq!(v["d"]["max_dave_protocol_version"], 1);
    }

    #[test]
    fn heartbeat_carries_seq_ack() {
        let Outgoing::Json(v) = heartbeat(99, Some(7)) else {
            panic!()
        };
        assert_eq!(v, json!({"op": 3, "d": {"t": 99, "seq_ack": 7}}));
        let Outgoing::Json(v) = heartbeat(99, None) else {
            panic!()
        };
        assert_eq!(v, json!({"op": 3, "d": {"t": 99}}));
    }

    #[test]
    fn decode_ready_and_seq() {
        let f = decode_text(r#"{"op":2,"seq":3,"d":{"ssrc":5,"ip":"1.2.3.4","port":50000,"modes":["aead_aes256_gcm_rtpsize"],"experiments":[]}}"#).unwrap();
        assert_eq!(f.seq, Some(3));
        assert_eq!(
            f.msg,
            Incoming::Ready(Ready {
                ssrc: 5,
                ip: "1.2.3.4".into(),
                port: 50000,
                modes: vec![MODE_AES256_GCM.into()],
                streams: vec![],
            })
        );
    }

    #[test]
    fn decode_speaking_and_clients() {
        let f = decode_text(r#"{"op":5,"d":{"user_id":"123","ssrc":77,"speaking":1}}"#).unwrap();
        assert_eq!(
            f.msg,
            Incoming::Speaking {
                user_id: Some(123),
                ssrc: 77,
                speaking: 1
            }
        );
        let f = decode_text(r#"{"op":11,"d":{"user_ids":["1","2"]}}"#).unwrap();
        assert_eq!(f.msg, Incoming::ClientsConnect(vec![1, 2]));
        let f = decode_text(r#"{"op":13,"d":{"user_id":"9"}}"#).unwrap();
        assert_eq!(f.msg, Incoming::ClientDisconnect(9));
        let f = decode_text(r#"{"op":6,"d":{"t":1234}}"#).unwrap();
        assert_eq!(f.msg, Incoming::HeartbeatAck { nonce: 1234 });
        let f = decode_text(r#"{"op":18,"d":{"user_id":"9","flags":2}}"#).unwrap();
        assert_eq!(f.msg, Incoming::Other(18));
    }

    #[test]
    fn decode_binary_dave() {
        let f = decode_binary(&[0, 9, 29, 0, 4, 0xAA, 0xBB]).unwrap();
        assert_eq!(f.seq, Some(9));
        assert_eq!(
            f.msg,
            Incoming::DaveAnnounceCommit {
                transition_id: 4,
                commit: vec![0xAA, 0xBB]
            }
        );
        let f = decode_binary(&[1, 0, 25, 1, 2, 3]).unwrap();
        assert_eq!(f.seq, Some(256));
        assert_eq!(f.msg, Incoming::DaveExternalSender(vec![1, 2, 3]));
        assert!(decode_binary(&[0, 1]).is_err());
        assert!(decode_binary(&[0, 1, 30, 5]).is_err());
        assert_eq!(
            Outgoing::Binary(26, vec![7, 8]).binary_frame().unwrap(),
            vec![26, 7, 8]
        );
    }

    #[test]
    fn session_description_debug_redacts_key() {
        let f = decode_text(r#"{"op":4,"d":{"mode":"aead_aes256_gcm_rtpsize","secret_key":[1,2,3],"dave_protocol_version":1}}"#).unwrap();
        let Incoming::SessionDescription(sd) = f.msg else {
            panic!()
        };
        assert_eq!(sd.dave_protocol_version, 1);
        assert!(!format!("{sd:?}").contains("[1, 2, 3]"));
    }

    #[test]
    fn close_codes() {
        assert_eq!(close_action(None), CloseAction::Resume);
        assert_eq!(close_action(Some(1006)), CloseAction::Resume);
        assert_eq!(close_action(Some(4015)), CloseAction::Resume);
        assert_eq!(close_action(Some(4014)), CloseAction::Fatal);
        assert_eq!(close_action(Some(4006)), CloseAction::Fatal);
    }

    #[test]
    fn video_payloads() {
        use crate::video::VideoCodec;
        let media = IdentifyMedia { video: true, streams: vec!["screen"], channel_id: Some(77) };
        let Outgoing::Json(v) = identify(1, 2, "s", "t", 1, &media) else { panic!() };
        assert_eq!(v["d"]["video"], true);
        assert_eq!(v["d"]["streams"], json!([{"type": "screen", "rid": "100", "quality": 100}]));
        assert_eq!(v["d"]["channel_id"], "77");

        let codecs = [
            VideoCodecDesc { codec: VideoCodec::H264, encode: true, decode: true },
            VideoCodecDesc { codec: VideoCodec::Av1, encode: false, decode: true },
        ];
        let Outgoing::Json(v) = select_protocol("1.2.3.4", 5, MODE_AES256_GCM, &codecs) else { panic!() };
        assert_eq!(v["d"]["codecs"][0]["name"], "opus");
        assert_eq!(v["d"]["codecs"][1], json!({"name": "H264", "type": "video", "priority": 1000, "payload_type": 103, "rtx_payload_type": 104, "encode": true, "decode": true}));
        assert_eq!(v["d"]["codecs"][2]["priority"], 2000);
        assert_eq!(v["d"]["codecs"][2]["payload_type"], 101);

        let send = VideoSend { kind: "video".into(), ssrc: 11, rtx_ssrc: 12, max_bitrate: 6_000_000, max_framerate: 60, width: 1920, height: 1080 };
        let Outgoing::Json(v) = video(10, Some(&send)) else { panic!() };
        assert_eq!(v["op"], 12);
        assert_eq!(v["d"]["video_ssrc"], 11);
        assert_eq!(v["d"]["streams"][0]["max_resolution"], json!({"type": "fixed", "width": 1920, "height": 1080}));
        let Outgoing::Json(v) = video(10, None) else { panic!() };
        assert_eq!(v["d"], json!({"audio_ssrc": 10, "video_ssrc": 0, "rtx_ssrc": 0, "streams": []}));

        let f = decode_text(r#"{"op":2,"d":{"ssrc":5,"ip":"1.2.3.4","port":1,"modes":[],"streams":[{"type":"video","ssrc":6,"rtx_ssrc":7,"rid":"100","quality":100,"active":false}]}}"#).unwrap();
        let Incoming::Ready(r) = f.msg else { panic!() };
        assert_eq!((r.streams[0].ssrc, r.streams[0].rtx_ssrc, r.streams[0].kind.as_str()), (6, 7, "video"));
        let f = decode_text(r#"{"op":12,"d":{"user_id":"9","audio_ssrc":1,"video_ssrc":2,"streams":[{"ssrc":2,"rtx_ssrc":3,"rid":"100","active":true,"quality":100}]}}"#).unwrap();
        let Incoming::Video(vi) = f.msg else { panic!() };
        assert_eq!((vi.user_id, vi.video_ssrc, vi.streams[0].rtx_ssrc, vi.streams[0].active), (Some(9), 2, 3, true));
        let f = decode_text(r#"{"op":4,"d":{"mode":"m","secret_key":[1],"video_codec":"H264"}}"#).unwrap();
        let Incoming::SessionDescription(sd) = f.msg else { panic!() };
        assert_eq!(sd.video_codec.as_deref(), Some("H264"));
        let f = decode_text(r#"{"op":14,"d":{"video_codec":"AV1"}}"#).unwrap();
        assert_eq!(f.msg, Incoming::SessionUpdate { video_codec: Some("AV1".into()) });
    }
}
