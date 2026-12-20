//! Go Live streams on the main gateway: op 18 create, 19 delete, 20 watch,
//! 21 ping, 22 set paused, and the STREAM_CREATE / STREAM_UPDATE /
//! STREAM_SERVER_UPDATE / STREAM_DELETE dispatches. The media itself goes
//! over a separate voice connection (corvid-voice `connect_stream`).
//!
//! Payload shapes follow the unofficial docs at docs.discord.food
//! (gateway-events "Create Stream" .. "Set Stream Paused", "Stream Object").
// SPDX-License-Identifier: MIT

use serde_json::{Value, json};

use crate::client::Client;
use crate::event::Event;
use crate::model::Id;

/// `guild:<guild>:<channel>:<owner>` or `call:<channel>:<owner>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StreamKey {
    pub guild: Option<Id>,
    pub channel: Id,
    pub owner: Id,
}

impl StreamKey {
    pub fn parse(s: &str) -> Option<StreamKey> {
        let parts: Vec<&str> = s.split(':').collect();
        let id = |p: &str| p.parse::<u64>().ok().map(Id);
        match parts.as_slice() {
            ["guild", g, c, o] => Some(StreamKey { guild: Some(id(g)?), channel: id(c)?, owner: id(o)? }),
            ["call", c, o] => Some(StreamKey { guild: None, channel: id(c)?, owner: id(o)? }),
            _ => None,
        }
    }
}

impl std::fmt::Display for StreamKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.guild {
            Some(g) => write!(f, "guild:{g}:{}:{}", self.channel, self.owner),
            None => write!(f, "call:{}:{}", self.channel, self.owner),
        }
    }
}

/// STREAM_CREATE / STREAM_UPDATE.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub key: StreamKey,
    pub rtc_server_id: Option<Id>,
    /// STREAM_CREATE only.
    pub rtc_channel_id: Option<Id>,
    pub region: Option<String>,
    pub viewer_ids: Vec<Id>,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Created(StreamInfo),
    Updated(StreamInfo),
    /// The stream's voice server (endpoint None: being reallocated).
    Server { key: StreamKey, endpoint: Option<String>, token: String },
    /// Reasons per the docs: user_requested, stream_ended, stream_full,
    /// unauthorized, safety_guild_rate_limited, parse_failed,
    /// invalid_channel.
    Deleted { key: StreamKey, reason: String, unavailable: bool },
}

fn id_of(d: &Value, k: &str) -> Option<Id> {
    match d.get(k)? {
        Value::String(s) => s.parse().ok().map(Id),
        Value::Number(n) => n.as_u64().map(Id),
        _ => None,
    }
}

fn info(d: &Value) -> Option<StreamInfo> {
    Some(StreamInfo {
        key: StreamKey::parse(d.get("stream_key")?.as_str()?)?,
        rtc_server_id: id_of(d, "rtc_server_id"),
        rtc_channel_id: id_of(d, "rtc_channel_id"),
        region: d.get("region").and_then(Value::as_str).map(str::to_owned),
        viewer_ids: d
            .get("viewer_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_u64()).map(Id)).collect())
            .unwrap_or_default(),
        paused: d.get("paused").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Handle a STREAM_* dispatch; false if `t` isn't one.
pub(crate) fn dispatch(t: &str, d: &Value, ev: &mut Vec<Event>) -> bool {
    let e = match t {
        "STREAM_CREATE" => info(d).map(StreamEvent::Created),
        "STREAM_UPDATE" => info(d).map(StreamEvent::Updated),
        "STREAM_SERVER_UPDATE" => (|| {
            Some(StreamEvent::Server {
                key: StreamKey::parse(d.get("stream_key")?.as_str()?)?,
                endpoint: d.get("endpoint").and_then(Value::as_str).map(|e| e.trim_start_matches("wss://").to_owned()),
                token: d.get("token")?.as_str()?.to_owned(),
            })
        })(),
        "STREAM_DELETE" => (|| {
            Some(StreamEvent::Deleted {
                key: StreamKey::parse(d.get("stream_key")?.as_str()?)?,
                reason: d.get("reason").and_then(Value::as_str).unwrap_or("").to_owned(),
                unavailable: d.get("unavailable").and_then(Value::as_bool).unwrap_or(false),
            })
        })(),
        _ => return false,
    };
    if let Some(e) = e {
        ev.push(Event::Stream(e));
    }
    true
}

impl Client {
    /// op 4 with `self_video` (camera on/off) as well as mute/deafen.
    pub fn set_voice_state_video(&self, guild: Option<Id>, channel: Option<Id>, self_mute: bool, self_deaf: bool, self_video: bool) {
        self.send_gw(json!({"op": 4, "d": {
            "guild_id": guild.map(|g| g.to_string()),
            "channel_id": channel.map(|c| c.to_string()),
            "self_mute": self_mute,
            "self_deaf": self_deaf,
            "self_video": self_video,
            "flags": 0,
        }}));
    }

    /// op 18: start Go Live in the voice channel we are in. The server
    /// answers with STREAM_CREATE and STREAM_SERVER_UPDATE.
    pub fn stream_create(&self, guild: Option<Id>, channel: Id, preferred_region: Option<&str>) {
        let mut d = json!({
            "type": if guild.is_some() { "guild" } else { "call" },
            "channel_id": channel.to_string(),
            "preferred_region": preferred_region,
        });
        if let Some(g) = guild {
            d["guild_id"] = json!(g.to_string());
        }
        self.send_gw(json!({"op": 18, "d": d}));
    }

    /// op 19: stop our stream, or stop watching someone's.
    pub fn stream_delete(&self, key: &StreamKey) {
        self.send_gw(json!({"op": 19, "d": {"stream_key": key.to_string()}}));
    }

    /// op 20: watch a stream (STREAM_CREATE + STREAM_SERVER_UPDATE follow).
    pub fn stream_watch(&self, key: &StreamKey) {
        self.send_gw(json!({"op": 20, "d": {"stream_key": key.to_string()}}));
    }

    /// op 21.
    pub fn stream_ping(&self, key: &StreamKey) {
        self.send_gw(json!({"op": 21, "d": {"stream_key": key.to_string()}}));
    }

    /// op 22.
    pub fn stream_set_paused(&self, key: &StreamKey, paused: bool) {
        self.send_gw(json!({"op": 22, "d": {"stream_key": key.to_string(), "paused": paused}}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        let k = StreamKey::parse("guild:1:2:3").unwrap();
        assert_eq!(k, StreamKey { guild: Some(Id(1)), channel: Id(2), owner: Id(3) });
        assert_eq!(k.to_string(), "guild:1:2:3");
        let c = StreamKey::parse("call:5:6").unwrap();
        assert_eq!((c.guild, c.channel, c.owner), (None, Id(5), Id(6)));
        assert_eq!(c.to_string(), "call:5:6");
        assert!(StreamKey::parse("test:1:2").is_none());
        assert!(StreamKey::parse("guild:x:2:3").is_none());
    }

    #[test]
    fn dispatches() {
        let mut ev = vec![];
        assert!(dispatch(
            "STREAM_CREATE",
            &json!({"stream_key": "guild:1:2:3", "rtc_server_id": "900", "rtc_channel_id": "901", "region": "us-east", "viewer_ids": ["7"], "paused": false}),
            &mut ev
        ));
        assert!(dispatch("STREAM_SERVER_UPDATE", &json!({"stream_key": "guild:1:2:3", "endpoint": "wss://x.discord.media:443", "token": "t"}), &mut ev));
        assert!(dispatch("STREAM_DELETE", &json!({"stream_key": "guild:1:2:3", "reason": "stream_full", "unavailable": false}), &mut ev));
        assert!(!dispatch("MESSAGE_CREATE", &json!({}), &mut ev));
        let key = StreamKey { guild: Some(Id(1)), channel: Id(2), owner: Id(3) };
        assert_eq!(
            ev[0],
            Event::Stream(StreamEvent::Created(StreamInfo {
                key: key.clone(),
                rtc_server_id: Some(Id(900)),
                rtc_channel_id: Some(Id(901)),
                region: Some("us-east".into()),
                viewer_ids: vec![Id(7)],
                paused: false
            }))
        );
        assert_eq!(ev[1], Event::Stream(StreamEvent::Server { key: key.clone(), endpoint: Some("x.discord.media:443".into()), token: "t".into() }));
        assert_eq!(ev[2], Event::Stream(StreamEvent::Deleted { key, reason: "stream_full".into(), unavailable: false }));
    }
}
