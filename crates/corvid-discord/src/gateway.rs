//! The gateway connection: zlib-stream JSON over WebSocket, heartbeats with
//! ACK tracking (zombie detection), identify as the web client, resume,
//! invalid-session handling and exponential-backoff reconnects.
// SPDX-License-Identifier: MIT

use crate::auth::Token;
use crate::dispatch::Dispatcher;
use crate::event::{ConnectionState, Event};
use crate::model::Id;
use crate::props::{CAPABILITIES, GATEWAY_URL, Props};
use crate::store::Store;
use flate2::{Decompress, FlushDecompress, Status as ZStatus};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// Commands from `Client` to the gateway task.
#[derive(Debug)]
pub(crate) enum GwCmd {
    /// A full payload `{"op":..,"d":..}`, already serialized.
    Send(String),
    Shutdown,
}

/// Upper bound for one decompressed gateway message (READY of huge
/// accounts is tens of MB; this stops zip bombs).
const MAX_MESSAGE: usize = 256 << 20;

/// One zlib-stream inflater per connection; message boundary = Z_SYNC_FLUSH
/// suffix 00 00 FF FF.
pub(crate) struct Inflater {
    z: Decompress,
    buf: Vec<u8>,
    out: Vec<u8>,
}

impl Inflater {
    pub fn new() -> Self {
        Inflater { z: Decompress::new(true), buf: Vec::new(), out: Vec::with_capacity(64 << 10) }
    }

    /// Feed one binary frame; returns a complete message when the frame
    /// ends one.
    pub fn push(&mut self, data: &[u8]) -> Result<Option<&[u8]>, String> {
        self.buf.extend_from_slice(data);
        if self.buf.len() > MAX_MESSAGE {
            return Err("gateway message too large".into());
        }
        if !self.buf.ends_with(&[0, 0, 0xff, 0xff]) {
            return Ok(None);
        }
        self.out.clear();
        let mut input: &[u8] = &self.buf;
        loop {
            let want = (input.len() * 4).clamp(64 << 10, 16 << 20);
            self.out.reserve(want);
            let before = self.z.total_in();
            let out_before = self.out.len();
            let status = self.z.decompress_vec(input, &mut self.out, FlushDecompress::Sync).map_err(|e| format!("inflate: {e}"))?;
            let used = (self.z.total_in() - before) as usize;
            input = &input[used..];
            if self.out.len() > MAX_MESSAGE {
                return Err("gateway message too large".into());
            }
            let room = self.out.len() < self.out.capacity();
            if status == ZStatus::StreamEnd || (input.is_empty() && room) {
                break;
            }
            if used == 0 && self.out.len() == out_before {
                if input.is_empty() {
                    break;
                }
                // no progress at all: malformed stream
                return Err("inflate stalled".into());
            }
        }
        self.buf.clear();
        Ok(Some(&self.out))
    }
}

#[derive(Serialize)]
struct Presence<'a> {
    status: &'a str,
    since: u64,
    activities: [(); 0],
    afk: bool,
}

#[derive(Serialize)]
struct ClientState {
    guild_versions: serde_json::Map<String, Value>,
}

/// Field order = the web client's identify.
#[derive(Serialize)]
struct Identify<'a> {
    token: &'a str,
    capabilities: u64,
    properties: crate::props::IdentifyProperties,
    presence: Presence<'a>,
    compress: bool,
    client_state: ClientState,
    qos_token: String,
}

pub(crate) fn identify_payload(token: &Token, props: &Props, status: crate::model::Status, first: bool) -> String {
    use crate::model::Status;
    // Offline (the default) = let the server apply the saved status, as
    // the web client does with "unknown" on a cold start.
    let status = match status {
        Status::Offline => "unknown",
        s => crate::proto::status_str(s),
    };
    let d = Identify {
        token: token.expose(),
        capabilities: CAPABILITIES,
        properties: props.identify_properties(first),
        presence: Presence { status, since: 0, activities: [], afk: false },
        compress: false,
        client_state: ClientState { guild_versions: Default::default() },
        qos_token: crate::props::qos_token(true),
    };
    #[derive(Serialize)]
    struct P<'a> {
        op: u8,
        d: Identify<'a>,
    }
    serde_json::to_string(&P { op: 2, d }).unwrap_or_default()
}

fn resume_payload(token: &Token, session_id: &str, seq: u64) -> String {
    #[derive(Serialize)]
    struct D<'a> {
        token: &'a str,
        session_id: &'a str,
        seq: u64,
    }
    #[derive(Serialize)]
    struct P<'a> {
        op: u8,
        d: D<'a>,
    }
    serde_json::to_string(&P { op: 6, d: D { token: token.expose(), session_id, seq } }).unwrap_or_default()
}

enum Outcome {
    Shutdown,
    LoggedOut(String),
    /// `resume`: keep the session for a RESUME; `established`: the session
    /// got READY/RESUMED (reset the backoff).
    Reconnect { resume: bool, established: bool, delay: Option<Duration> },
}

pub(crate) struct Gateway {
    pub token: Token,
    pub url: String,
    pub props: Arc<dyn Fn() -> Arc<Props> + Send + Sync>,
    pub proxy: String,
    pub status: crate::model::Status,
    pub store: Arc<RwLock<Store>>,
    pub events: async_channel::Sender<Event>,
    pub cmds: mpsc::UnboundedReceiver<GwCmd>,
    pub dispatcher: Dispatcher,
    pub subscriptions: Arc<Mutex<HashMap<Id, Value>>>,
    session_id: Option<String>,
    resume_url: Option<String>,
    seq: Option<u64>,
    identified_once: bool,
}

fn with_query(base: &str) -> String {
    let base = base.trim_end_matches('/');
    format!("{base}/?encoding=json&v=9&compress=zlib-stream")
}

impl Gateway {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        token: Token,
        props: Arc<dyn Fn() -> Arc<Props> + Send + Sync>,
        proxy: String,
        status: crate::model::Status,
        store: Arc<RwLock<Store>>,
        events: async_channel::Sender<Event>,
        cmds: mpsc::UnboundedReceiver<GwCmd>,
        dispatcher: Dispatcher,
        subscriptions: Arc<Mutex<HashMap<Id, Value>>>,
    ) -> Self {
        Gateway {
            token,
            url: GATEWAY_URL.to_owned(),
            props,
            proxy,
            status,
            store,
            events,
            cmds,
            dispatcher,
            subscriptions,
            session_id: None,
            resume_url: None,
            seq: None,
            identified_once: false,
        }
    }

    fn emit(&self, e: Event) {
        let _ = self.events.try_send(e);
    }

    pub async fn run(mut self) {
        let mut attempt: u32 = 0;
        loop {
            let resumable = self.session_id.is_some() && self.seq.is_some();
            let url = match (&self.resume_url, resumable) {
                (Some(r), true) => with_query(r),
                _ => self.url.clone(),
            };
            let props = (self.props)();
            let connect = tokio::time::timeout(Duration::from_secs(20), crate::ws::connect(&url, &props, &self.proxy));
            let outcome = match connect.await.unwrap_or_else(|_| Err("connect timed out".into())) {
                Ok(ws) => self.session(ws, resumable).await,
                Err(e) => {
                    log::warn!("gateway connect failed: {e}");
                    Outcome::Reconnect { resume: resumable, established: false, delay: None }
                }
            };
            let delay = match outcome {
                Outcome::Shutdown => return,
                Outcome::LoggedOut(why) => {
                    self.emit(Event::Connection(ConnectionState::LoggedOut(why)));
                    return;
                }
                Outcome::Reconnect { resume, established, delay } => {
                    if !resume {
                        self.session_id = None;
                        self.seq = None;
                        self.resume_url = None;
                    }
                    if established {
                        attempt = 0;
                    }
                    delay
                }
            };
            attempt += 1;
            self.emit(Event::Connection(ConnectionState::Reconnecting(attempt)));
            let backoff = delay.unwrap_or_else(|| {
                if attempt == 1 {
                    Duration::from_millis(rand::random_range(250..1500))
                } else {
                    let base = 1000u64.saturating_mul(1 << attempt.min(6)).min(60_000);
                    Duration::from_millis(base + rand::random_range(0..base / 2 + 1))
                }
            });
            // Wait, but stay responsive to shutdown.
            let sleep = tokio::time::sleep(backoff);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    _ = &mut sleep => break,
                    c = self.cmds.recv() => match c {
                        None | Some(GwCmd::Shutdown) => return,
                        Some(GwCmd::Send(_)) => {} // not connected: drop
                    }
                }
            }
        }
    }

    async fn session(&mut self, mut ws: crate::ws::Ws, resumable: bool) -> Outcome {
        let mut z = Inflater::new();
        let mut heartbeat: Option<tokio::time::Interval> = None;
        let mut acked = true;
        let mut established = false;
        let hello_deadline = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(hello_deadline);
        let mut got_hello = false;

        loop {
            let tick = async {
                match heartbeat.as_mut() {
                    Some(i) => {
                        i.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = &mut hello_deadline, if !got_hello => {
                    log::warn!("gateway: no HELLO");
                    return Outcome::Reconnect { resume: resumable, established, delay: None };
                }
                _ = tick => {
                    if !acked {
                        log::warn!("gateway: heartbeat not acknowledged; reconnecting");
                        let _ = ws.close(Some(CloseFrame { code: CloseCode::from(4000), reason: "zombie".into() })).await;
                        return Outcome::Reconnect { resume: true, established, delay: Some(Duration::from_millis(200)) };
                    }
                    acked = false;
                    if ws.send(WsMessage::text(self.heartbeat())).await.is_err() {
                        return Outcome::Reconnect { resume: true, established, delay: None };
                    }
                }
                cmd = self.cmds.recv() => match cmd {
                    None | Some(GwCmd::Shutdown) => {
                        let _ = ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() })).await;
                        return Outcome::Shutdown;
                    }
                    Some(GwCmd::Send(p)) => {
                        if established && ws.send(WsMessage::text(p)).await.is_err() {
                            return Outcome::Reconnect { resume: true, established, delay: None };
                        }
                    }
                },
                msg = ws.next() => {
                    let text: Option<String> = match msg {
                        None | Some(Err(_)) => return Outcome::Reconnect { resume: true, established, delay: None },
                        Some(Ok(WsMessage::Binary(b))) => match z.push(&b) {
                            Ok(Some(out)) => Some(String::from_utf8_lossy(out).into_owned()),
                            Ok(None) => None,
                            Err(e) => {
                                log::warn!("gateway: {e}");
                                return Outcome::Reconnect { resume: false, established, delay: None };
                            }
                        },
                        Some(Ok(WsMessage::Text(t))) => Some(t.as_str().to_owned()),
                        Some(Ok(WsMessage::Close(f))) => {
                            let code = f.as_ref().map(|f| u16::from(f.code)).unwrap_or(1006);
                            return self.on_close(code, established);
                        }
                        Some(Ok(_)) => None,
                    };
                    let Some(text) = text else { continue };
                    let Ok(v) = serde_json::from_str::<Value>(&text) else {
                        log::warn!("gateway: unparseable payload");
                        continue;
                    };
                    drop(text);
                    let op = v.get("op").and_then(Value::as_u64).unwrap_or(u64::MAX);
                    match op {
                        10 => {
                            got_hello = true;
                            let iv = v.pointer("/d/heartbeat_interval").and_then(Value::as_u64).unwrap_or(41_250).max(1000);
                            let jitter = Duration::from_millis((iv as f64 * rand::random::<f64>()) as u64);
                            let mut i = tokio::time::interval_at(tokio::time::Instant::now() + jitter, Duration::from_millis(iv));
                            i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            heartbeat = Some(i);
                            acked = true;
                            let payload = match (&self.session_id, self.seq, resumable) {
                                (Some(sid), Some(seq), true) => resume_payload(&self.token, sid, seq),
                                _ => {
                                    let first = !self.identified_once;
                                    self.identified_once = true;
                                    identify_payload(&self.token, &(self.props)(), self.status, first)
                                }
                            };
                            if ws.send(WsMessage::text(payload)).await.is_err() {
                                return Outcome::Reconnect { resume: resumable, established, delay: None };
                            }
                        }
                        11 => acked = true,
                        1 => {
                            if ws.send(WsMessage::text(self.heartbeat())).await.is_err() {
                                return Outcome::Reconnect { resume: true, established, delay: None };
                            }
                        }
                        7 => {
                            let _ = ws.close(Some(CloseFrame { code: CloseCode::from(4000), reason: "reconnect".into() })).await;
                            return Outcome::Reconnect { resume: true, established, delay: Some(Duration::from_millis(100)) };
                        }
                        9 => {
                            let can_resume = v.get("d").and_then(Value::as_bool).unwrap_or(false);
                            let _ = ws.close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() })).await;
                            let delay = Duration::from_millis(rand::random_range(1000..5000));
                            return Outcome::Reconnect { resume: can_resume, established, delay: Some(delay) };
                        }
                        0 => {
                            if let Some(s) = v.get("s").and_then(Value::as_u64) {
                                self.seq = Some(s);
                            }
                            let t = v.get("t").and_then(Value::as_str).unwrap_or("");
                            let d = v.get("d").unwrap_or(&Value::Null);
                            if t == "READY" {
                                self.session_id = d.get("session_id").and_then(Value::as_str).map(str::to_owned);
                                self.resume_url = d.get("resume_gateway_url").and_then(Value::as_str).map(str::to_owned);
                            }
                            let events = {
                                let mut store = self.store.write();
                                self.dispatcher.apply(&mut store, t, d)
                            };
                            for e in events {
                                self.emit(e);
                            }
                            if !self.dispatcher.log_ops.is_empty() {
                                let ops = std::mem::take(&mut self.dispatcher.log_ops);
                                if let Some(h) = self.dispatcher.hooks.clone() {
                                    let (store, events) = (self.store.clone(), self.events.clone());
                                    tokio::task::spawn_blocking(move || crate::msglog_hook::run_ops(&h, ops, &store, &events));
                                }
                            }
                            if t == "READY" || t == "RESUMED" {
                                established = true;
                                self.emit(Event::Connection(ConnectionState::Connected));
                                if t == "READY" {
                                    // Re-send the guild subscriptions the UI had.
                                    let subs = self.subscriptions.lock().clone();
                                    if !subs.is_empty() {
                                        for p in subscription_payloads(&subs) {
                                            let _ = ws.send(WsMessage::text(p)).await;
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn heartbeat(&self) -> String {
        match self.seq {
            Some(s) => format!(r#"{{"op":1,"d":{s}}}"#),
            None => r#"{"op":1,"d":null}"#.to_owned(),
        }
    }

    fn on_close(&self, code: u16, established: bool) -> Outcome {
        match code {
            4004 => Outcome::LoggedOut("Discord rejected the login token (4004). Log in again.".into()),
            4010..=4014 => Outcome::LoggedOut(format!("gateway refused the connection ({code})")),
            4007 | 4009 => Outcome::Reconnect { resume: false, established, delay: None },
            4003 => Outcome::Reconnect { resume: false, established, delay: None },
            4008 => Outcome::Reconnect { resume: true, established, delay: Some(Duration::from_secs(5)) },
            _ => Outcome::Reconnect { resume: true, established, delay: None },
        }
    }
}

/// op 37 payloads, split under the web client's 15 KiB budget.
pub(crate) fn subscription_payloads(subs: &HashMap<Id, Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = serde_json::Map::new();
    let mut size = 0;
    for (g, v) in subs {
        let n = g.to_string().len() + v.to_string().len() + 6;
        if size + n > 15_360 && !cur.is_empty() {
            out.push(serde_json::json!({"op": 37, "d": {"subscriptions": Value::Object(std::mem::take(&mut cur))}}).to_string());
            size = 0;
        }
        cur.insert(g.to_string(), v.clone());
        size += n;
    }
    if !cur.is_empty() {
        out.push(serde_json::json!({"op": 37, "d": {"subscriptions": Value::Object(cur)}}).to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn compress_stream(msgs: &[&str]) -> Vec<Vec<u8>> {
        let mut c = Compress::new(Compression::default(), true);
        msgs.iter()
            .map(|m| {
                let mut out = Vec::with_capacity(m.len() + 64);
                c.compress_vec(m.as_bytes(), &mut out, FlushCompress::Sync).unwrap();
                while out.capacity() == out.len() {
                    out.reserve(1024);
                    c.compress_vec(&[], &mut out, FlushCompress::Sync).unwrap();
                }
                out
            })
            .collect()
    }

    /// A local fake gateway: HELLO → IDENTIFY → READY → heartbeat → server
    /// drops → client RESUMEs with the right seq → RESUMED → 4004 → LoggedOut.
    #[tokio::test]
    async fn fake_gateway_identify_heartbeat_resume_logout() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("ws://127.0.0.1:{port}");

        async fn send_z(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, c: &mut Compress, v: Value) {
            let s = v.to_string();
            let mut out = Vec::with_capacity(s.len() + 1024);
            c.compress_vec(s.as_bytes(), &mut out, FlushCompress::Sync).unwrap();
            ws.send(WsMessage::Binary(out.into())).await.unwrap();
        }
        async fn recv_json(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> Value {
            loop {
                match ws.next().await.unwrap().unwrap() {
                    WsMessage::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
                    _ => continue,
                }
            }
        }

        let base2 = base.clone();
        let server = tokio::spawn(async move {
            // connection 1
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let mut c = Compress::new(Compression::default(), true);
            send_z(&mut ws, &mut c, serde_json::json!({"op": 10, "d": {"heartbeat_interval": 1000}})).await;
            let id = recv_json(&mut ws).await;
            assert_eq!(id["op"], 2);
            assert_eq!(id["d"]["token"], "test-token");
            assert_eq!(id["d"]["properties"]["gateway_connect_reasons"], "COLD_START");
            send_z(&mut ws, &mut c, serde_json::json!({"op": 0, "s": 1, "t": "READY", "d": {
                "user": {"id": "1", "username": "me"}, "users": [], "guilds": [], "private_channels": [],
                "session_id": "sess-1", "resume_gateway_url": base2
            }})).await;
            send_z(&mut ws, &mut c, serde_json::json!({"op": 0, "s": 2, "t": "RELATIONSHIP_ADD", "d": {"id": "2", "type": 1, "user": {"id": "2", "username": "a"}}})).await;
            let hb = recv_json(&mut ws).await;
            assert_eq!(hb, serde_json::json!({"op": 1, "d": 2}));
            send_z(&mut ws, &mut c, serde_json::json!({"op": 11})).await;
            // drop the connection without a close frame
            drop(ws);

            // connection 2: must be a RESUME
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let mut c = Compress::new(Compression::default(), true);
            send_z(&mut ws, &mut c, serde_json::json!({"op": 10, "d": {"heartbeat_interval": 1000}})).await;
            let r = recv_json(&mut ws).await;
            assert_eq!(r, serde_json::json!({"op": 6, "d": {"token": "test-token", "session_id": "sess-1", "seq": 2}}));
            send_z(&mut ws, &mut c, serde_json::json!({"op": 0, "s": 3, "t": "RESUMED", "d": {}})).await;
            ws.close(Some(CloseFrame { code: CloseCode::from(4004), reason: "Authentication failed.".into() })).await.unwrap();
            let _ = ws.next().await;
        });

        let (ev_tx, ev_rx) = async_channel::unbounded();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let store = Arc::new(RwLock::new(Store::default()));
        let props = Arc::new(Props::new(698_700, "en-US"));
        let mut gw = Gateway::new(
            Token::new("test-token".into()),
            Arc::new(move || props.clone()),
            String::new(),
            crate::model::Status::Online,
            store.clone(),
            ev_tx,
            cmd_rx,
            Dispatcher::new(false, Arc::new(Mutex::new(None))),
            Arc::new(Mutex::new(HashMap::new())),
        );
        gw.url = with_query(&base);
        tokio::time::timeout(Duration::from_secs(20), gw.run()).await.expect("gateway loop finished");
        server.await.unwrap();

        let mut conn = Vec::new();
        while let Ok(e) = ev_rx.try_recv() {
            if let Event::Connection(c) = e {
                conn.push(c);
            }
        }
        assert_eq!(
            conn,
            vec![
                ConnectionState::Connected,
                ConnectionState::Reconnecting(1),
                ConnectionState::Connected,
                ConnectionState::LoggedOut("Discord rejected the login token (4004). Log in again.".into()),
            ]
        );
        let s = store.read();
        assert_eq!(s.session_id.as_deref(), Some("sess-1"));
        assert_eq!(s.relationships.len(), 1);
    }

    #[test]
    fn inflater_one_stream_many_messages() {
        let big = format!(r#"{{"op":0,"d":"{}"}}"#, "x".repeat(300_000));
        let msgs = [r#"{"op":10,"d":{"heartbeat_interval":41250}}"#, big.as_str(), r#"{"op":11}"#];
        let frames = compress_stream(&msgs);
        let mut z = Inflater::new();
        for (f, m) in frames.iter().zip(msgs) {
            // split each message across two frames to test buffering
            let (a, b) = f.split_at(f.len() / 2);
            assert_eq!(z.push(a).unwrap(), None);
            assert_eq!(z.push(b).unwrap().unwrap(), m.as_bytes());
        }
    }

    #[test]
    fn identify_shape() {
        let props = Props::new(698_700, "en-US");
        let p = identify_payload(&Token::new("tok".into()), &props, crate::model::Status::Offline, true);
        let v: Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["op"], 2);
        assert_eq!(v["d"]["capabilities"], 1_767_421);
        assert_eq!(v["d"]["compress"], false);
        assert_eq!(v["d"]["presence"]["status"], "unknown");
        assert_eq!(v["d"]["client_state"]["guild_versions"], serde_json::json!({}));
        assert_eq!(v["d"]["properties"]["client_build_number"], 698_700);
        assert_eq!(v["d"]["properties"]["gateway_connect_reasons"], "COLD_START");
        assert_eq!(v["d"]["qos_token"], "CgIIAQ==");
        // key order as the web client sends it
        let order = ["\"token\"", "\"capabilities\"", "\"properties\"", "\"presence\"", "\"compress\"", "\"client_state\"", "\"qos_token\""];
        let pos: Vec<usize> = order.iter().map(|k| p.find(k).unwrap()).collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn subscription_split() {
        let mut subs = HashMap::new();
        for i in 0..400u64 {
            subs.insert(Id(1_000_000_000_000_000 + i), serde_json::json!({"typing": true, "activities": true, "threads": true, "channels": {"123456789012345678": [[0, 99]]}}));
        }
        let p = subscription_payloads(&subs);
        assert!(p.len() > 1);
        assert!(p.iter().all(|x| x.len() < 16_500));
        let total: usize = p.iter().map(|x| serde_json::from_str::<Value>(x).unwrap()["d"]["subscriptions"].as_object().unwrap().len()).sum();
        assert_eq!(total, 400);
    }
}
