//! End-to-end tests of the voice connection against a local fake voice
//! server (websocket + UDP peer) speaking enough of gateway v8. Never
//! touches Discord.
// SPDX-License-Identifier: MIT

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::VoiceEvent;
use crate::crypto::{self, Mode, OPUS_SILENCE, RtpHeader, TransportCipher};
use crate::dave::Dave;
use crate::dave::tests::{TestExternalSender, USER_B};
use crate::dsp::TxOut;
use crate::net::{self, NetConfig, NetIo};
use crate::proto::{self, op};
use crate::rx::{RxCtl, RxPacket};

const T: Duration = Duration::from_secs(5);
const KEY: [u8; 32] = [0x42; 32];
const CLIENT_USER: u64 = 99;
const CHANNEL: u64 = crate::dave::tests::CHANNEL;
const PEER_SSRC: u32 = 7000;
const CLIENT_SSRC: u32 = 5000;

/// One accepted voice websocket on the fake server. Heartbeats are acked
/// automatically (recording `seq_ack`); everything else is handed to the
/// test script.
struct ServerConn {
    inbox: mpsc::UnboundedReceiver<Message>,
    out: mpsc::UnboundedSender<Message>,
    seq_acks: Arc<Mutex<Vec<Option<u64>>>>,
    headers: Vec<(String, String)>,
}

impl ServerConn {
    async fn accept(listener: &TcpListener) -> ServerConn {
        let (tcp, _) = timeout(T, listener.accept())
            .await
            .expect("client connects")
            .unwrap();
        let headers = Arc::new(Mutex::new(vec![]));
        let h2 = headers.clone();
        #[allow(clippy::result_large_err)]
        let cb =
            move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                  resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                let mut h = h2.lock().unwrap();
                for (k, v) in req.headers() {
                    h.push((k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()));
                }
                h.push(("uri".into(), req.uri().to_string()));
                Ok(resp)
            };
        let ws = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (in_tx, inbox) = mpsc::unbounded_channel();
        let seq_acks = Arc::new(Mutex::new(vec![]));
        let acks = seq_acks.clone();
        let out2 = out.clone();
        tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                let close = matches!(m, Message::Close(_));
                if sink.send(m).await.is_err() || close {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(Ok(m)) = stream.next().await {
                if let Message::Text(t) = &m {
                    let v: Value = serde_json::from_str(t).unwrap();
                    if v["op"] == op::HEARTBEAT {
                        acks.lock().unwrap().push(v["d"]["seq_ack"].as_u64());
                        let _ = out2.send(Message::text(
                            json!({"op": 6, "d": {"t": v["d"]["t"]}}).to_string(),
                        ));
                        continue;
                    }
                }
                if in_tx.send(m).is_err() {
                    break;
                }
            }
        });
        let headers = headers.lock().unwrap().clone();
        ServerConn {
            inbox,
            out,
            seq_acks,
            headers,
        }
    }

    fn send_json(&self, v: Value) {
        self.out.send(Message::text(v.to_string())).unwrap();
    }

    fn send_binary(&self, seq: u16, opcode: u8, payload: &[u8]) {
        let mut b = seq.to_be_bytes().to_vec();
        b.push(opcode);
        b.extend_from_slice(payload);
        self.out.send(Message::binary(b)).unwrap();
    }

    fn close(&self, code: u16) {
        let _ = self.out.send(Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "test".into(),
        })));
    }

    async fn next(&mut self) -> Message {
        timeout(T, self.inbox.recv())
            .await
            .expect("message from client")
            .expect("connection open")
    }

    async fn next_json(&mut self) -> Value {
        loop {
            match self.next().await {
                Message::Text(t) => return serde_json::from_str(&t).unwrap(),
                Message::Binary(b) => panic!("unexpected binary op {}", b[0]),
                _ => continue,
            }
        }
    }

    async fn next_binary(&mut self) -> (u8, Vec<u8>) {
        loop {
            match self.next().await {
                Message::Binary(b) => return (b[0], b[1..].to_vec()),
                Message::Text(t) => panic!("unexpected text {t}"),
                _ => continue,
            }
        }
    }
}

struct Client {
    tx: mpsc::Sender<TxOut>,
    rx: rtrb::Consumer<RxPacket>,
    ctl: std::sync::mpsc::Receiver<RxCtl>,
    events: async_channel::Receiver<VoiceEvent>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Client {
    fn start(port: u16) -> Client {
        let cfg = NetConfig {
            url: format!("ws://127.0.0.1:{port}/?v=8"),
            server_id: 111,
            user_id: CLIENT_USER,
            channel_id: CHANNEL,
            session_id: "session-1".into(),
            token: "voice-token".into(),
            media: Default::default(),
        };
        let (tx, tx_rx) = mpsc::channel(64);
        let (prod, rx) = rtrb::RingBuffer::new(64);
        let (ctl_tx, ctl) = std::sync::mpsc::channel();
        let (ev_tx, events) = async_channel::unbounded();
        let (sd_tx, sd_rx) = oneshot::channel();
        tokio::spawn(net::run(
            cfg,
            NetIo {
                tx: tx_rx,
                rx: prod,
                rx_ctl: ctl_tx,
                events: ev_tx,
                shutdown: sd_rx,
                privacy_code: Default::default(),
                video: crate::netvideo::VideoIo::new(None).0,
            },
        ));
        Client {
            tx,
            rx,
            ctl,
            events,
            shutdown: Some(sd_tx),
        }
    }

    async fn event(&self) -> VoiceEvent {
        timeout(T, self.events.recv())
            .await
            .expect("voice event")
            .unwrap()
    }

    /// Wait for an event matching `f`, skipping Pings.
    async fn wait_for(&self, f: impl Fn(&VoiceEvent) -> bool) -> VoiceEvent {
        let deadline = tokio::time::Instant::now() + T;
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for an event"
            );
            let e = self.event().await;
            if f(&e) {
                return e;
            }
            assert!(
                !matches!(e, VoiceEvent::Disconnected(_)),
                "disconnected early: {e:?}"
            );
        }
    }

    async fn packets(&mut self, n: usize) -> Vec<RxPacket> {
        let mut got = vec![];
        let deadline = tokio::time::Instant::now() + T;
        while got.len() < n {
            match self.rx.pop() {
                Ok(p) => got.push(p),
                Err(_) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "only {} of {n} packets",
                        got.len()
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
        got
    }
}

/// Handshake up to session description: identify, hello, ready, IP
/// discovery, select protocol. Returns the client's UDP address.
async fn handshake(
    conn: &mut ServerConn,
    udp: &UdpSocket,
    dave_version: u16,
) -> std::net::SocketAddr {
    let ident = conn.next_json().await;
    assert_eq!(ident["op"], op::IDENTIFY);
    assert_eq!(ident["d"]["server_id"], "111");
    assert_eq!(ident["d"]["user_id"], CLIENT_USER.to_string());
    assert_eq!(ident["d"]["session_id"], "session-1");
    assert_eq!(ident["d"]["token"], "voice-token");
    assert_eq!(ident["d"]["max_dave_protocol_version"], 1);
    conn.send_json(json!({"op": 8, "d": {"heartbeat_interval": 100.0, "v": 8}}));
    conn.send_json(json!({"op": 2, "seq": 1, "d": {
        "ssrc": CLIENT_SSRC, "ip": "127.0.0.1", "port": udp.local_addr().unwrap().port(),
        "modes": [proto::MODE_XCHACHA20, proto::MODE_AES256_GCM, "xsalsa20_poly1305"], "experiments": []
    }}));
    let mut buf = [0u8; 2048];
    let (n, client) = timeout(T, udp.recv_from(&mut buf)).await.unwrap().unwrap();
    assert_eq!(n, crypto::IP_DISCOVERY_LEN);
    assert_eq!(&buf[..2], &[0, 1]);
    assert_eq!(
        u32::from_be_bytes(buf[4..8].try_into().unwrap()),
        CLIENT_SSRC
    );
    udp.send_to(
        &crypto::ip_discovery_response(CLIENT_SSRC, "127.0.0.1", client.port()),
        client,
    )
    .await
    .unwrap();
    let sel = conn.next_json().await;
    assert_eq!(sel["op"], op::SELECT_PROTOCOL);
    assert_eq!(sel["d"]["protocol"], "udp");
    assert_eq!(
        sel["d"]["data"]["mode"],
        proto::MODE_AES256_GCM,
        "prefers AES-GCM"
    );
    assert_eq!(sel["d"]["data"]["address"], "127.0.0.1");
    assert_eq!(sel["d"]["data"]["port"], client.port());
    conn.send_json(json!({"op": 4, "seq": 2, "d": {
        "mode": proto::MODE_AES256_GCM, "secret_key": KEY.to_vec(), "dave_protocol_version": dave_version,
        "audio_codec": "opus", "media_session_id": "x"
    }}));
    client
}

fn rtp_from_peer(cipher: &TransportCipher, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    cipher
        .seal_rtp(
            &RtpHeader {
                sequence: seq,
                timestamp: seq as u32 * 960,
                ssrc: PEER_SSRC,
            },
            payload,
            seq as u32,
            &mut out,
        )
        .unwrap();
    out
}

async fn recv_client_rtp(udp: &UdpSocket, cipher: &TransportCipher) -> crypto::RtpIn {
    let mut buf = [0u8; 2048];
    loop {
        let (n, _) = timeout(T, udp.recv_from(&mut buf))
            .await
            .expect("RTP from client")
            .unwrap();
        if n == 4 {
            continue; // keepalive
        }
        return cipher.open_rtp(&buf[..n]).expect("client RTP decrypts");
    }
}

#[tokio::test]
async fn transport_end_to_end_with_resume() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::start(listener.local_addr().unwrap().port());
    let cipher = TransportCipher::new(Mode::Aes256Gcm, &KEY).unwrap();

    let mut conn = ServerConn::accept(&listener).await;
    let get = |k: &str| {
        conn.headers
            .iter()
            .find(|(h, _)| h == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(get("origin").as_deref(), Some("https://discord.com"));
    assert!(get("user-agent").unwrap().contains("Chrome/"));
    assert_eq!(get("uri").as_deref(), Some("/?v=8"));

    assert_eq!(client.event().await, VoiceEvent::Connecting);
    let client_addr = handshake(&mut conn, &udp, 0).await;
    assert_eq!(
        client
            .wait_for(|e| matches!(e, VoiceEvent::Connected))
            .await,
        VoiceEvent::Connected
    );
    assert_eq!(
        client.wait_for(|e| matches!(e, VoiceEvent::E2ee(_))).await,
        VoiceEvent::E2ee(None)
    );

    // Heartbeats flow with seq_ack and produce Ping events.
    client.wait_for(|e| matches!(e, VoiceEvent::Ping(_))).await;
    assert!(
        conn.seq_acks.lock().unwrap().contains(&Some(2)),
        "{:?}",
        conn.seq_acks.lock().unwrap()
    );

    // SSRC mapping (op 5) reaches the playback side.
    conn.send_json(
        json!({"op": 5, "seq": 3, "d": {"user_id": "42", "ssrc": PEER_SSRC, "speaking": 1}}),
    );
    conn.send_json(json!({"op": 11, "seq": 4, "d": {"user_ids": ["42"]}}));

    // Peer audio: transport-decrypted, delivered in order with the SSRC.
    for s in 0..3u16 {
        udp.send_to(
            &rtp_from_peer(&cipher, 100 + s, &[0xFC, s as u8, 1, 2, 3]),
            client_addr,
        )
        .await
        .unwrap();
    }
    // RTCP and garbage are ignored.
    udp.send_to(&[0x81, 201, 0, 1, 0, 0, 0, 1], client_addr)
        .await
        .unwrap();
    udp.send_to(&[1, 2, 3], client_addr).await.unwrap();
    let pkts = client.packets(3).await;
    for (i, p) in pkts.iter().enumerate() {
        assert_eq!(p.ssrc, PEER_SSRC);
        assert_eq!(p.sequence, 100 + i as u16);
        assert_eq!(p.payload(), &[0xFC, i as u8, 1, 2, 3]);
    }
    let ctl = loop {
        if let Ok(c) = client.ctl.try_recv() {
            break c;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(
        ctl,
        RxCtl::Map {
            ssrc: PEER_SSRC,
            user: 42,
            speaking: 1
        }
    );

    // Our audio: op 5 speaking first, then RTP with consecutive seq/ts.
    client.tx.send(TxOut::Speaking(true)).await.unwrap();
    for i in 0..3u8 {
        client
            .tx
            .send(TxOut::Opus(vec![0x78, i, i, i]))
            .await
            .unwrap();
    }
    let sp = conn.next_json().await;
    assert_eq!(sp["op"], op::SPEAKING);
    assert_eq!(sp["d"]["speaking"], 1);
    assert_eq!(sp["d"]["ssrc"], CLIENT_SSRC);
    let mut prev: Option<crypto::RtpIn> = None;
    for i in 0..3u8 {
        let r = recv_client_rtp(&udp, &cipher).await;
        assert_eq!(r.ssrc, CLIENT_SSRC);
        assert_eq!(r.payload_type, 120);
        assert_eq!(r.payload, vec![0x78, i, i, i]);
        if let Some(p) = &prev {
            assert_eq!(r.sequence, p.sequence.wrapping_add(1));
            assert_eq!(r.timestamp, p.timestamp.wrapping_add(960));
        }
        prev = Some(r);
    }
    // End of spurt: silence frames then speaking 0.
    for _ in 0..5 {
        client
            .tx
            .send(TxOut::Opus(OPUS_SILENCE.to_vec()))
            .await
            .unwrap();
    }
    client.tx.send(TxOut::Speaking(false)).await.unwrap();
    for _ in 0..5 {
        assert_eq!(recv_client_rtp(&udp, &cipher).await.payload, OPUS_SILENCE);
    }
    let sp = conn.next_json().await;
    assert_eq!(
        (sp["op"].as_u64(), sp["d"]["speaking"].as_u64()),
        (Some(5), Some(0))
    );

    // Server crash (4015): client reconnects and resumes with seq_ack.
    conn.close(4015);
    let mut conn2 = ServerConn::accept(&listener).await;
    let resume = conn2.next_json().await;
    assert_eq!(resume["op"], op::RESUME);
    assert_eq!(resume["d"]["server_id"], "111");
    assert_eq!(resume["d"]["session_id"], "session-1");
    assert_eq!(resume["d"]["token"], "voice-token");
    assert_eq!(resume["d"]["seq_ack"], 4);
    conn2.send_json(json!({"op": 8, "d": {"heartbeat_interval": 100.0}}));
    conn2.send_json(json!({"op": 9, "d": null}));
    // (Frames queued before the resume completes are dropped as stale.)
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Same UDP session keeps working after the resume.
    client.tx.send(TxOut::Opus(vec![0x78, 9])).await.unwrap();
    assert_eq!(recv_client_rtp(&udp, &cipher).await.payload, vec![0x78, 9]);
    let sp = conn2.next_json().await;
    assert_eq!(
        (sp["op"].as_u64(), sp["d"]["speaking"].as_u64()),
        (Some(5), Some(1)),
        "op 5 re-sent after resume"
    );
    udp.send_to(&rtp_from_peer(&cipher, 200, &[0xFC, 9]), client_addr)
        .await
        .unwrap();
    assert_eq!(client.packets(1).await[0].payload(), &[0xFC, 9]);

    // Kicked (4014): fatal, no reconnect, Disconnected carries the reason.
    conn2.close(4014);
    let ev = client
        .wait_for(|e| matches!(e, VoiceEvent::Disconnected(_)))
        .await;
    let VoiceEvent::Disconnected(reason) = ev else {
        unreachable!()
    };
    assert!(reason.contains("4014"), "{reason}");
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "must not reconnect"
    );
    drop(client.shutdown.take());
}

#[tokio::test]
async fn shutdown_closes_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::start(listener.local_addr().unwrap().port());
    let mut conn = ServerConn::accept(&listener).await;
    handshake(&mut conn, &udp, 0).await;
    client
        .wait_for(|e| matches!(e, VoiceEvent::Connected))
        .await;
    // Dropping the shutdown sender (VoiceHandle drop) ends the session.
    drop(client.shutdown.take());
    client
        .wait_for(|e| matches!(e, VoiceEvent::Disconnected(_)))
        .await;
    loop {
        match timeout(T, conn.inbox.recv()).await.unwrap() {
            Some(Message::Close(_)) | None => break,
            Some(_) => {}
        }
    }
}

/// Full DAVE path over the wire: the fake server plays the MLS external
/// sender; an in-test `Dave` is the other participant (user B).
#[tokio::test]
async fn dave_end_to_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::start(listener.local_addr().unwrap().port());
    let cipher = TransportCipher::new(Mode::Aes256Gcm, &KEY).unwrap();
    let mut conn = ServerConn::accept(&listener).await;
    conn.send_json(json!({"op": 11, "seq": 0, "d": {"user_ids": [USER_B.to_string()]}}));
    let client_addr = handshake(&mut conn, &udp, 1).await;
    client
        .wait_for(|e| matches!(e, VoiceEvent::Connected))
        .await;

    // Client sends its key package right after op 4.
    let (opc, kp_client) = conn.next_binary().await;
    assert_eq!(opc, op::DAVE_MLS_KEY_PACKAGE);

    // Audio before the group exists is held back, not sent in the clear.
    client
        .tx
        .send(TxOut::Opus(vec![0x78, 1, 2, 3]))
        .await
        .unwrap();

    let es = TestExternalSender::new(CHANNEL);
    let mut b = Dave::new(USER_B, CHANNEL);
    b.clients_connect(&[CLIENT_USER]);
    let kp_b = b.on_session_description(1);
    let crate::proto::Outgoing::Binary(_, kp_b) = &kp_b[0] else {
        panic!()
    };
    b.on_external_sender(&es.marshalled());
    conn.send_binary(5, op::DAVE_MLS_EXTERNAL_SENDER, &es.marshalled());
    let _ = kp_client;

    // Server asks the client to add B; client commits.
    conn.send_binary(6, op::DAVE_MLS_PROPOSALS, &es.propose_add(0, kp_b));
    let (opc, cw) = conn.next_binary().await;
    assert_eq!(opc, op::DAVE_MLS_COMMIT_WELCOME);
    let commit_len = {
        use openmls::prelude::{MlsMessageIn, tls_codec::Deserialize};
        let mut rest: &[u8] = &cw;
        let _ = MlsMessageIn::tls_deserialize(&mut rest).unwrap();
        cw.len() - rest.len()
    };
    let (commit, welcome) = cw.split_at(commit_len);
    let mut ann = 3u16.to_be_bytes().to_vec();
    ann.extend_from_slice(commit);
    conn.send_binary(7, op::DAVE_MLS_ANNOUNCE_COMMIT_TRANSITION, &ann);
    b.on_welcome(3, welcome);
    let ready = conn.next_json().await;
    assert_eq!(ready["op"], op::DAVE_TRANSITION_READY);
    assert_eq!(ready["d"]["transition_id"], 3);
    conn.send_json(json!({"op": 22, "seq": 8, "d": {"transition_id": 3}}));
    b.on_execute_transition(3);
    assert_eq!(
        client.wait_for(|e| matches!(e, VoiceEvent::E2ee(_))).await,
        VoiceEvent::E2ee(Some(1))
    );

    // Client -> B: transport-decrypt at the server, DAVE-decrypt as B.
    // (The frame sent before the key never arrives.)
    client.tx.send(TxOut::Speaking(true)).await.unwrap();
    let frame = vec![0x78, 0xAB, 0xCD, 0xEF, 1, 2, 3, 4, 5, 6];
    client.tx.send(TxOut::Opus(frame.clone())).await.unwrap();
    let sp = conn.next_json().await;
    assert_eq!(sp["op"], op::SPEAKING);
    let r = recv_client_rtp(&udp, &cipher).await;
    assert_ne!(r.payload, frame, "E2EE: server must not see plaintext");
    let (plain, _) = b.decrypt(Some(CLIENT_USER), &r.payload);
    assert_eq!(plain.unwrap(), frame);

    // B -> client: map B's SSRC, send a DAVE frame, client decrypts.
    conn.send_json(json!({"op": 5, "seq": 9, "d": {"user_id": USER_B.to_string(), "ssrc": PEER_SSRC, "speaking": 1}}));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let enc = b.encrypt(&frame).unwrap().into_owned();
    udp.send_to(&rtp_from_peer(&cipher, 1, &enc), client_addr)
        .await
        .unwrap();
    // A plaintext frame from B is rejected (no passthrough in an E2EE call).
    udp.send_to(&rtp_from_peer(&cipher, 2, &frame), client_addr)
        .await
        .unwrap();
    let enc2 = b.encrypt(&[0x78, 7]).unwrap().into_owned();
    udp.send_to(&rtp_from_peer(&cipher, 3, &enc2), client_addr)
        .await
        .unwrap();
    let got = client.packets(2).await;
    assert_eq!(got[0].payload(), &frame[..]);
    assert_eq!(got[1].payload(), &[0x78, 7]);
    assert_eq!(got[1].sequence, 3);

    // Downgrade (a non-DAVE client joins): op 21 v0 -> ready -> op 22.
    conn.send_json(json!({"op": 21, "seq": 10, "d": {"transition_id": 4, "protocol_version": 0}}));
    let ready = conn.next_json().await;
    assert_eq!(
        (ready["op"].as_u64(), ready["d"]["transition_id"].as_u64()),
        (Some(23), Some(4))
    );
    conn.send_json(json!({"op": 22, "seq": 11, "d": {"transition_id": 4}}));
    assert_eq!(
        client.wait_for(|e| matches!(e, VoiceEvent::E2ee(_))).await,
        VoiceEvent::E2ee(None)
    );
    client.tx.send(TxOut::Opus(frame.clone())).await.unwrap();
    assert_eq!(recv_client_rtp(&udp, &cipher).await.payload, frame);
    drop(client.shutdown.take());
}

fn handle_cfg(port: u16) -> NetConfig {
    NetConfig {
        url: format!("ws://127.0.0.1:{port}/?v=8"),
        server_id: 111,
        user_id: CLIENT_USER,
        channel_id: CHANNEL,
        session_id: "session-1".into(),
        token: "voice-token".into(),
        media: Default::default(),
    }
}

async fn wait_event(
    events: &async_channel::Receiver<VoiceEvent>,
    f: impl Fn(&VoiceEvent) -> bool,
) -> VoiceEvent {
    let deadline = tokio::time::Instant::now() + T;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for an event"
        );
        let e = timeout(T, events.recv())
            .await
            .expect("event")
            .expect("channel open");
        if f(&e) {
            return e;
        }
    }
}

/// The public handle (without audio devices): connects on its own
/// thread/runtime, and dropping it disconnects.
#[tokio::test]
async fn handle_lifecycle_drop_disconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (handle, events) = crate::VoiceHandle::connect_test(
        handle_cfg(listener.local_addr().unwrap().port()),
        Default::default(),
        false,
    );
    let mut conn = ServerConn::accept(&listener).await;
    handshake(&mut conn, &udp, 0).await;
    wait_event(&events, |e| matches!(e, VoiceEvent::Connected)).await;
    handle.set_mute(true);
    handle.set_deaf(true);
    handle.set_ptt(true);
    handle.set_user_volume(corvid_discord::model::Id(42), 0.5);
    handle.set_config(crate::VoiceConfig {
        output_volume: 0.5,
        ..Default::default()
    });
    assert_eq!(handle.privacy_code(), None);
    handle.disconnect();
    wait_event(&events, |e| matches!(e, VoiceEvent::Disconnected(_))).await;
    loop {
        match timeout(T, conn.inbox.recv()).await.unwrap() {
            Some(Message::Close(_)) | None => break,
            Some(_) => {}
        }
    }
}

/// Whole stack with real audio threads against the fake server: the
/// server streams a 440 Hz Opus tone (played to the default sink) and
/// receives our push-to-talk mic frames. Ignored: needs a Pulse server.
/// Run with `PULSE_SOURCE=resolve-no-mic PULSE_SINK=<null sink>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn handle_with_audio_against_fake_server() {
    use opus2::{Application, Channels, Encoder};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let cipher = TransportCipher::new(Mode::Aes256Gcm, &KEY).unwrap();
    let (handle, events) = crate::VoiceHandle::connect_test(
        handle_cfg(listener.local_addr().unwrap().port()),
        crate::VoiceConfig {
            push_to_talk: true,
            ..Default::default()
        },
        true,
    );
    let mut conn = ServerConn::accept(&listener).await;
    let client_addr = handshake(&mut conn, &udp, 0).await;
    wait_event(&events, |e| matches!(e, VoiceEvent::Connected)).await;
    conn.send_json(
        json!({"op": 5, "seq": 3, "d": {"user_id": "42", "ssrc": PEER_SSRC, "speaking": 1}}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Optional: record the sink monitor to check what came out of the
    // speakers and when.
    let monitor = std::env::var("CORVID_VOICE_MONITOR").ok().map(|src| {
        std::thread::spawn(move || {
            let rec = crate::audio::open_record_for_test(&src);
            let t0 = std::time::Instant::now();
            let mut bytes = [0u8; 480 * 4];
            let mut levels = vec![];
            for _ in 0..150 {
                rec.read(&mut bytes).unwrap();
                let block: Vec<f32> = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect();
                levels.push((t0.elapsed(), crate::dsp::level_dbfs(&block)));
            }
            (t0, levels)
        })
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let first_send = std::time::Instant::now();

    // 1 s of tone from "user 42", paced at 20 ms.
    let mut enc = Encoder::new(48000, Channels::Stereo, Application::Voip).unwrap();
    for f in 0..50u16 {
        let pcm: Vec<f32> = (0..960)
            .flat_map(|i| {
                let t = (f as usize * 960 + i) as f32 / 48000.0;
                let v = 0.05 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                [v, v]
            })
            .collect();
        let mut buf = [0u8; 1275];
        let n = enc.encode_float(&pcm, &mut buf).unwrap();
        udp.send_to(&rtp_from_peer(&cipher, f, &buf[..n]), client_addr)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if let Some(m) = monitor {
        let (t0, levels) = tokio::task::spawn_blocking(move || m.join().unwrap())
            .await
            .unwrap();
        let onset = levels
            .iter()
            .find(|(_, l)| *l > -45.0)
            .map(|(t, _)| t0 + *t);
        let onset = onset.expect("tone reached the sink");
        let peak = levels.iter().map(|(_, l)| *l).fold(-100f32, f32::max);
        eprintln!(
            "packet send -> tone at sink monitor: {:?} (jitter buffer + output buffer + monitor capture); level {peak:.1} dBFS",
            onset.saturating_duration_since(first_send)
        );
        // 0.05 amplitude sine, mono monitor: RMS 0.035 = -29 dBFS.
        assert!((peak + 29.0).abs() < 3.0, "tone level {peak}");
    }
    let ev = wait_event(&events, |e| matches!(e, VoiceEvent::Speaking { .. })).await;
    assert_eq!(
        ev,
        VoiceEvent::Speaking {
            user: corvid_discord::model::Id(42),
            speaking: true
        }
    );

    // Push-to-talk: our (silent) mic frames reach the server.
    handle.set_ptt(true);
    wait_event(&events, |e| matches!(e, VoiceEvent::SelfSpeaking(true))).await;
    let sp = conn.next_json().await;
    assert_eq!(sp["op"], op::SPEAKING);
    let mut frames = 0;
    let t0 = std::time::Instant::now();
    while frames < 10 {
        let r = recv_client_rtp(&udp, &cipher).await;
        assert_eq!(r.ssrc, CLIENT_SSRC);
        frames += 1;
    }
    eprintln!("10 mic frames in {:?}", t0.elapsed());
    handle.set_ptt(false);
    wait_event(&events, |e| matches!(e, VoiceEvent::SelfSpeaking(false))).await;
    drop(handle);
    wait_event(&events, |e| matches!(e, VoiceEvent::Disconnected(_))).await;
}

// ------------------------------------------------------------------ video

const CLIENT_VIDEO_SSRC: u32 = 5001;
const CLIENT_RTX_SSRC: u32 = 5002;
const PEER_VIDEO_SSRC: u32 = 7001;
const PEER_RTX_SSRC: u32 = 7002;

struct VideoClient {
    c: Client,
    v: crate::netvideo::VideoIoPeer,
    frames: std::sync::mpsc::Receiver<crate::netvideo::RxFrame>,
}

impl VideoClient {
    fn start(port: u16) -> VideoClient {
        use crate::proto::VideoCodecDesc;
        use crate::video::VideoCodec;
        let cfg = NetConfig {
            url: format!("ws://127.0.0.1:{port}/?v=8"),
            server_id: 111,
            user_id: CLIENT_USER,
            channel_id: CHANNEL,
            session_id: "session-1".into(),
            token: "voice-token".into(),
            media: crate::netvideo::MediaCfg {
                video: true,
                streams: vec!["video"],
                codecs: vec![
                    VideoCodecDesc { codec: VideoCodec::H264, encode: true, decode: true },
                    VideoCodecDesc { codec: VideoCodec::Av1, encode: false, decode: true },
                ],
                sink_wants: true,
                ..Default::default()
            },
        };
        let (tx, tx_rx) = mpsc::channel(64);
        let (prod, rx) = rtrb::RingBuffer::new(64);
        let (ctl_tx, ctl) = std::sync::mpsc::channel();
        let (ev_tx, events) = async_channel::unbounded();
        let (sd_tx, sd_rx) = oneshot::channel();
        let (ftx, frames) = std::sync::mpsc::sync_channel(16);
        let (video, v) = crate::netvideo::VideoIo::new(Some(ftx));
        tokio::spawn(net::run(cfg, NetIo { tx: tx_rx, rx: prod, rx_ctl: ctl_tx, events: ev_tx, shutdown: sd_rx, privacy_code: Default::default(), video }));
        VideoClient { c: Client { tx, rx, ctl, events, shutdown: Some(sd_tx) }, v, frames }
    }

    async fn frame(&self) -> crate::netvideo::RxFrame {
        let deadline = tokio::time::Instant::now() + T;
        loop {
            if let Ok(f) = self.frames.try_recv() {
                return f;
            }
            assert!(tokio::time::Instant::now() < deadline, "no video frame");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Like `handshake`, for a video connection: checks identify/select
/// protocol video fields, offers a stream slot in Ready, picks H264.
async fn video_handshake(conn: &mut ServerConn, udp: &UdpSocket, dave_version: u16) -> std::net::SocketAddr {
    let ident = conn.next_json().await;
    assert_eq!(ident["op"], op::IDENTIFY);
    assert_eq!(ident["d"]["video"], true);
    assert_eq!(ident["d"]["streams"], json!([{"type": "video", "rid": "100", "quality": 100}]));
    conn.send_json(json!({"op": 8, "d": {"heartbeat_interval": 100.0, "v": 8}}));
    conn.send_json(json!({"op": 2, "seq": 1, "d": {
        "ssrc": CLIENT_SSRC, "ip": "127.0.0.1", "port": udp.local_addr().unwrap().port(),
        "modes": [proto::MODE_XCHACHA20, proto::MODE_AES256_GCM], "experiments": [],
        "streams": [{"type": "video", "ssrc": CLIENT_VIDEO_SSRC, "rtx_ssrc": CLIENT_RTX_SSRC, "rid": "100", "quality": 100, "active": false}]
    }}));
    let mut buf = [0u8; 2048];
    let (_, client) = timeout(T, udp.recv_from(&mut buf)).await.unwrap().unwrap();
    udp.send_to(&crypto::ip_discovery_response(CLIENT_SSRC, "127.0.0.1", client.port()), client).await.unwrap();
    let sel = conn.next_json().await;
    assert_eq!(sel["op"], op::SELECT_PROTOCOL);
    let codecs = sel["d"]["codecs"].as_array().expect("codecs");
    let find = |n: &str| codecs.iter().find(|c| c["name"] == n).unwrap_or_else(|| panic!("{n} offered: {codecs:?}")).clone();
    let opus = find("opus");
    assert_eq!((opus["type"].as_str(), opus["payload_type"].as_u64()), (Some("audio"), Some(120)));
    let h264 = find("H264");
    assert_eq!(h264["type"], "video");
    assert_eq!((h264["payload_type"].as_u64(), h264["rtx_payload_type"].as_u64()), (Some(103), Some(104)));
    assert_eq!((h264["encode"].as_bool(), h264["decode"].as_bool()), (Some(true), Some(true)));
    let av1 = find("AV1");
    assert_eq!((av1["payload_type"].as_u64(), av1["encode"].as_bool()), (Some(101), Some(false)));
    assert!(h264["priority"].as_u64().unwrap() % 1000 == 0);
    conn.send_json(json!({"op": 4, "seq": 2, "d": {
        "mode": proto::MODE_AES256_GCM, "secret_key": KEY.to_vec(), "dave_protocol_version": dave_version,
        "audio_codec": "opus", "video_codec": "H264", "media_session_id": "x"
    }}));
    client
}

/// A synthetic H264 access unit: SPS, PPS and a ~3 KB IDR slice
/// (no start-code emulation in the body).
fn h264_keyframe(tag: u8) -> Vec<u8> {
    let mut f = vec![0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40, 0x16, 0xEC, 0x04, 0x40];
    f.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
    f.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, tag]);
    f.extend((0..3000u32).map(|i| ((i * 7 + tag as u32) % 250) as u8 + 1));
    f
}

fn peer_video_rtp(cipher: &TransportCipher, pt: u8, ssrc: u32, seq: u16, ts: u32, marker: bool, payload: &[u8], nonce: u32) -> Vec<u8> {
    let mut out = vec![];
    let h = crypto::RtpHeaderV { payload_type: pt, marker, sequence: seq, timestamp: ts, ssrc };
    cipher.seal_rtp_ext(&h, &crypto::video_ext(), payload, nonce, &mut out).unwrap();
    out
}

enum Dgram {
    Rtp(crypto::RtpIn),
    Rtcp(Vec<crate::video::rtcp::Rtcp>),
}

async fn recv_client_dgram(udp: &UdpSocket, cipher: &TransportCipher) -> Dgram {
    let mut buf = [0u8; 2048];
    loop {
        let (n, _) = timeout(T, udp.recv_from(&mut buf)).await.expect("datagram from client").unwrap();
        match crypto::classify(&buf[..n]) {
            crypto::Datagram::Rtp => return Dgram::Rtp(cipher.open_rtp(&buf[..n]).expect("RTP decrypts")),
            crypto::Datagram::Rtcp => return Dgram::Rtcp(crate::video::rtcp::parse(&cipher.open_rtcp(&buf[..n]).expect("RTCP decrypts"))),
            crypto::Datagram::Other => continue,
        }
    }
}

/// Collect the client's video packets of one frame (until the marker).
async fn recv_video_frame(udp: &UdpSocket, cipher: &TransportCipher) -> Vec<crypto::RtpIn> {
    let mut pkts = vec![];
    loop {
        if let Dgram::Rtp(r) = recv_client_dgram(udp, cipher).await
            && r.payload_type != 120
        {
            let end = r.marker;
            pkts.push(r);
            if end {
                return pkts;
            }
        }
    }
}

async fn next_json_op(conn: &mut ServerConn, opcode: u8) -> Value {
    loop {
        let v = conn.next_json().await;
        if v["op"] == opcode {
            return v;
        }
    }
}

/// Video over the fake server with transport encryption only: negotiation
/// (identify / select_protocol / op 12 / op 15), H264 RTP out with the
/// playout-delay extension, NACK -> RTX, PLI -> keyframe, sender reports,
/// and the receive side (op 12 mapping, loss -> NACK -> RTX recovery,
/// frame delivered for decoding, op 13 ends it).
#[tokio::test]
async fn video_end_to_end_transport() {
    use crate::video::rtcp::{self, Rtcp};
    use crate::video::{EncodedFrame, MAX_PAYLOAD, VideoCodec};
    use std::sync::atomic::Ordering;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut vc = VideoClient::start(listener.local_addr().unwrap().port());
    let cipher = TransportCipher::new(Mode::Aes256Gcm, &KEY).unwrap();
    let mut conn = ServerConn::accept(&listener).await;
    let client_addr = video_handshake(&mut conn, &udp, 0).await;
    vc.c.wait_for(|e| matches!(e, VoiceEvent::Connected)).await;
    let wants = next_json_op(&mut conn, op::MEDIA_SINK_WANTS).await;
    assert_eq!(wants["d"], json!({"any": 100}));
    assert_eq!(vc.v.codec.load(Ordering::Relaxed), 1, "H264 negotiated for the encoder");

    // Start sending: op 12 announces the stream from Ready.
    vc.v.keyframe.store(false, Ordering::Relaxed);
    vc.v.ctl.send(crate::netvideo::VideoCtl::Start { width: 1280, height: 720, fps: 30, max_bitrate: 2_500_000 }).unwrap();
    let v12 = next_json_op(&mut conn, op::VIDEO).await;
    assert_eq!(v12["d"]["audio_ssrc"], CLIENT_SSRC);
    assert_eq!(v12["d"]["video_ssrc"], CLIENT_VIDEO_SSRC);
    assert_eq!(v12["d"]["rtx_ssrc"], CLIENT_RTX_SSRC);
    let s = &v12["d"]["streams"][0];
    assert_eq!((s["type"].as_str(), s["ssrc"].as_u64(), s["active"].as_bool()), (Some("video"), Some(CLIENT_VIDEO_SSRC as u64), Some(true)));
    assert_eq!((s["max_framerate"].as_u64(), s["max_resolution"]["width"].as_u64(), s["max_resolution"]["height"].as_u64()), (Some(30), Some(1280), Some(720)));
    assert!(vc.v.keyframe.swap(false, Ordering::Relaxed), "start asks the encoder for a keyframe");

    // Frame out: H264 FU-A packets, marker on the last, same timestamp.
    let frame = h264_keyframe(1);
    vc.v.tx.send(EncodedFrame { codec: VideoCodec::H264, data: frame.clone(), keyframe: true, rtp_ts: 9000, captured: std::time::Instant::now() }).await.unwrap();
    let pkts = recv_video_frame(&udp, &cipher).await;
    assert!(pkts.len() >= 3, "{} packets", pkts.len());
    for (i, p) in pkts.iter().enumerate() {
        assert_eq!((p.ssrc, p.payload_type, p.timestamp), (CLIENT_VIDEO_SSRC, 103, 9000));
        assert!(p.payload.len() <= MAX_PAYLOAD);
        if i > 0 {
            assert_eq!(p.sequence, pkts[i - 1].sequence.wrapping_add(1));
        }
    }
    let payloads: Vec<Vec<u8>> = pkts.iter().map(|p| p.payload.clone()).collect();
    assert_eq!(VideoCodec::H264.depacketize(&payloads).unwrap(), frame);

    // NACK for the second packet -> RTX on the RTX SSRC with the OSN.
    let lost = pkts[1].sequence;
    let mut sealed = vec![];
    cipher.seal_rtcp(&rtcp::nack(PEER_SSRC, CLIENT_VIDEO_SSRC, &[lost]), 1, &mut sealed).unwrap();
    udp.send_to(&sealed, client_addr).await.unwrap();
    let dl = tokio::time::Instant::now() + T;
    let rtx = loop {
        assert!(tokio::time::Instant::now() < dl, "timed out waiting (line 1008)");
        if let Dgram::Rtp(r) = recv_client_dgram(&udp, &cipher).await
            && r.payload_type == 104
        {
            break r;
        }
    };
    assert_eq!((rtx.ssrc, rtx.timestamp), (CLIENT_RTX_SSRC, 9000));
    assert_eq!(u16::from_be_bytes([rtx.payload[0], rtx.payload[1]]), lost);
    assert_eq!(&rtx.payload[2..], &pkts[1].payload[..]);

    // PLI -> the encoder is asked for a keyframe.
    cipher.seal_rtcp(&rtcp::pli(PEER_SSRC, CLIENT_VIDEO_SSRC), 2, &mut sealed).unwrap();
    udp.send_to(&sealed, client_addr).await.unwrap();
    let deadline = tokio::time::Instant::now() + T;
    while !vc.v.keyframe.load(Ordering::Relaxed) {
        assert!(tokio::time::Instant::now() < deadline, "PLI did not request a keyframe");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(vc.v.stats.lock().unwrap().retransmits, 1);

    // Sender report within ~2 s.
    let dl = tokio::time::Instant::now() + T;
    let sr = loop {
        assert!(tokio::time::Instant::now() < dl, "timed out waiting (line 1030)");
        if let Dgram::Rtcp(r) = recv_client_dgram(&udp, &cipher).await
            && let Some(sr) = r.into_iter().find(|r| matches!(r, Rtcp::Sr { .. }))
        {
            break sr;
        }
    };
    let Rtcp::Sr { ssrc, packets, .. } = sr else { unreachable!() };
    assert_eq!((ssrc, packets), (CLIENT_VIDEO_SSRC, pkts.len() as u32));

    // Receive: op 12 maps user 42's video.
    conn.send_json(json!({"op": 12, "seq": 3, "d": {"user_id": "42", "audio_ssrc": PEER_SSRC, "video_ssrc": PEER_VIDEO_SSRC,
        "streams": [{"type": "video", "rid": "100", "ssrc": PEER_VIDEO_SSRC, "rtx_ssrc": PEER_RTX_SSRC, "active": true, "quality": 100}]}}));
    assert_eq!(
        vc.c.wait_for(|e| matches!(e, VoiceEvent::Video { .. })).await,
        VoiceEvent::Video { user: corvid_discord::model::Id(42), active: true }
    );
    let rf = h264_keyframe(2);
    let rp = VideoCodec::H264.packetize(&rf, MAX_PAYLOAD);
    assert!(rp.len() >= 3);
    // First a delta-only frame before any keyframe: dropped (and PLI'd).
    // Then the keyframe with packet 1 lost.
    let base = 1000u16;
    for (i, p) in rp.iter().enumerate() {
        if i == 1 {
            continue;
        }
        let pkt = peer_video_rtp(&cipher, 103, PEER_VIDEO_SSRC, base + i as u16, 180_000, i + 1 == rp.len(), p, 10 + i as u32);
        udp.send_to(&pkt, client_addr).await.unwrap();
    }
    let dl = tokio::time::Instant::now() + T;
    let nack = loop {
        assert!(tokio::time::Instant::now() < dl, "timed out waiting (line 1060)");
        if let Dgram::Rtcp(r) = recv_client_dgram(&udp, &cipher).await
            && let Some(n) = r.into_iter().find(|r| matches!(r, Rtcp::Nack { .. }))
        {
            break n;
        }
    };
    let Rtcp::Nack { sender, media, lost } = nack else { unreachable!() };
    assert_eq!((sender, media, lost), (CLIENT_SSRC, PEER_VIDEO_SSRC, vec![base + 1]));
    assert!(vc.frames.try_recv().is_err(), "incomplete frame must not be decoded");
    let mut rtx_payload = (base + 1).to_be_bytes().to_vec();
    rtx_payload.extend_from_slice(&rp[1]);
    udp.send_to(&peer_video_rtp(&cipher, 104, PEER_RTX_SSRC, 1, 180_000, false, &rtx_payload, 50), client_addr).await.unwrap();
    let got = vc.frame().await;
    assert_eq!((got.ssrc, got.user, got.codec), (PEER_VIDEO_SSRC, Some(42), VideoCodec::H264));
    assert_eq!(got.data, rf);

    // A decoder failure report turns into a PLI for that SSRC.
    // (PLIs are rate limited to one per 500 ms per SSRC.)
    tokio::time::sleep(Duration::from_millis(550)).await;
    vc.v.need_key.send(PEER_VIDEO_SSRC).unwrap();
    let dl = tokio::time::Instant::now() + T;
    loop {
        assert!(tokio::time::Instant::now() < dl, "timed out waiting (line 1079)");
        if let Dgram::Rtcp(r) = recv_client_dgram(&udp, &cipher).await
            && r.iter().any(|r| matches!(r, Rtcp::Pli { media, .. } if *media == PEER_VIDEO_SSRC))
        {
            break;
        }
    }

    // Peer leaves: video ends.
    conn.send_json(json!({"op": 13, "seq": 4, "d": {"user_id": "42"}}));
    assert_eq!(
        vc.c.wait_for(|e| matches!(e, VoiceEvent::Video { .. })).await,
        VoiceEvent::Video { user: corvid_discord::model::Id(42), active: false }
    );

    // Stop: op 12 with no streams.
    vc.v.ctl.send(crate::netvideo::VideoCtl::Stop).unwrap();
    let v12 = next_json_op(&mut conn, op::VIDEO).await;
    assert_eq!((v12["d"]["video_ssrc"].as_u64(), v12["d"]["streams"].as_array().map(|a| a.len())), (Some(0), Some(0)));
    drop(vc.c.shutdown.take());
}

/// DAVE-encrypted video between the client and an in-test participant B,
/// both directions, through RTP packetization on the wire.
#[tokio::test]
async fn video_end_to_end_dave() {
    use crate::video::{EncodedFrame, MAX_PAYLOAD, VideoCodec, h264};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut vc = VideoClient::start(listener.local_addr().unwrap().port());
    let cipher = TransportCipher::new(Mode::Aes256Gcm, &KEY).unwrap();
    let mut conn = ServerConn::accept(&listener).await;
    conn.send_json(json!({"op": 11, "seq": 0, "d": {"user_ids": [USER_B.to_string()]}}));
    let client_addr = video_handshake(&mut conn, &udp, 1).await;
    vc.c.wait_for(|e| matches!(e, VoiceEvent::Connected)).await;
    let mut b = dave_join(&mut conn, &vc.c).await;

    vc.v.ctl.send(crate::netvideo::VideoCtl::Start { width: 1280, height: 720, fps: 30, max_bitrate: 2_500_000 }).unwrap();
    next_json_op(&mut conn, op::VIDEO).await;
    let frame = h264_keyframe(3);
    vc.v.tx.send(EncodedFrame { codec: VideoCodec::H264, data: frame.clone(), keyframe: true, rtp_ts: 3000, captured: std::time::Instant::now() }).await.unwrap();
    let pkts = recv_video_frame(&udp, &cipher).await;
    let payloads: Vec<Vec<u8>> = pkts.iter().map(|p| p.payload.clone()).collect();
    let wire = VideoCodec::H264.depacketize(&payloads).unwrap();
    assert_ne!(wire, frame, "the server must not see the plaintext frame");
    let (plain, _) = b.decrypt_media(Some(CLIENT_USER), davey::MediaType::VIDEO, &wire);
    let plain = plain.expect("B decrypts the client's video");
    assert_eq!(h264::split_nals(&plain), h264::split_nals(&frame));

    // B -> client.
    conn.send_json(json!({"op": 12, "seq": 20, "d": {"user_id": USER_B.to_string(), "audio_ssrc": PEER_SSRC, "video_ssrc": PEER_VIDEO_SSRC,
        "streams": [{"type": "video", "rid": "100", "ssrc": PEER_VIDEO_SSRC, "rtx_ssrc": PEER_RTX_SSRC, "active": true, "quality": 100}]}}));
    vc.c.wait_for(|e| matches!(e, VoiceEvent::Video { active: true, .. })).await;
    let bf = h264_keyframe(4);
    let enc = b.encrypt_video(davey::Codec::H264, &bf).unwrap().into_owned();
    for (i, p) in VideoCodec::H264.packetize(&enc, MAX_PAYLOAD).iter().enumerate() {
        let n = VideoCodec::H264.packetize(&enc, MAX_PAYLOAD).len();
        udp.send_to(&peer_video_rtp(&cipher, 103, PEER_VIDEO_SSRC, 500 + i as u16, 90_000, i + 1 == n, p, 100 + i as u32), client_addr).await.unwrap();
    }
    let got = vc.frame().await;
    assert_eq!(got.user, Some(USER_B));
    assert_eq!(h264::split_nals(&got.data), h264::split_nals(&bf));
    drop(vc.c.shutdown.take());
}

/// The DAVE join dance from `dave_end_to_end`, as a helper: returns B
/// once the client reports E2EE active.
async fn dave_join(conn: &mut ServerConn, client: &Client) -> Dave {
    let (opc, _kp) = conn.next_binary().await;
    assert_eq!(opc, op::DAVE_MLS_KEY_PACKAGE);
    let es = TestExternalSender::new(CHANNEL);
    let mut b = Dave::new(USER_B, CHANNEL);
    b.clients_connect(&[CLIENT_USER]);
    let kp_b = b.on_session_description(1);
    let crate::proto::Outgoing::Binary(_, kp_b) = &kp_b[0] else { panic!() };
    b.on_external_sender(&es.marshalled());
    conn.send_binary(5, op::DAVE_MLS_EXTERNAL_SENDER, &es.marshalled());
    conn.send_binary(6, op::DAVE_MLS_PROPOSALS, &es.propose_add(0, kp_b));
    let cw = loop {
        match conn.next().await {
            Message::Binary(m) if m[0] == op::DAVE_MLS_COMMIT_WELCOME => break m[1..].to_vec(),
            _ => continue,
        }
    };
    let commit_len = {
        use openmls::prelude::{MlsMessageIn, tls_codec::Deserialize};
        let mut rest: &[u8] = &cw;
        let _ = MlsMessageIn::tls_deserialize(&mut rest).unwrap();
        cw.len() - rest.len()
    };
    let (commit, welcome) = cw.split_at(commit_len);
    let mut ann = 3u16.to_be_bytes().to_vec();
    ann.extend_from_slice(commit);
    conn.send_binary(7, op::DAVE_MLS_ANNOUNCE_COMMIT_TRANSITION, &ann);
    b.on_welcome(3, welcome);
    next_json_op(conn, op::DAVE_TRANSITION_READY).await;
    conn.send_json(json!({"op": 22, "seq": 8, "d": {"transition_id": 3}}));
    b.on_execute_transition(3);
    assert_eq!(client.wait_for(|e| matches!(e, VoiceEvent::E2ee(_))).await, VoiceEvent::E2ee(Some(1)));
    b
}

/// 1080p60 screen-share path cost: test-pattern source -> encoder thread
/// (NVENC) -> net task (DAVE passthrough, RTP, AES-GCM) -> fake server,
/// 5 s. Prints capture->wire latency and process CPU.
/// `cargo test --release -p corvid-voice share_1080p60_pipeline -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs NVENC; benchmark"]
async fn share_1080p60_pipeline() {
    use crate::video::pipeline::{EncoderLink, VideoOptions, spawn_encoder};
    use crate::video::source::{FrameSlot, spawn_test_pattern};
    use std::sync::atomic::AtomicBool;
    fn cpu() -> Duration {
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        Duration::from_micros((u.ru_utime.tv_sec as u64 + u.ru_stime.tv_sec as u64) * 1_000_000 + u.ru_utime.tv_usec as u64 + u.ru_stime.tv_usec as u64)
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let vc = VideoClient::start(listener.local_addr().unwrap().port());
    let mut conn = ServerConn::accept(&listener).await;
    video_handshake(&mut conn, &udp, 0).await;
    vc.c.wait_for(|e| matches!(e, VoiceEvent::Connected)).await;
    // CORVID_BENCH_SIZE=2560x1440 benchmarks another source size.
    let (bw, bh) = std::env::var("CORVID_BENCH_SIZE").ok().and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))).unwrap_or((1920, 1080));
    let opts = VideoOptions { fps: 60, max_height: Some(bh), bitrate: 0, hardware: true };
    vc.v.ctl.send(crate::netvideo::VideoCtl::Start { width: bw, height: bh, fps: 60, max_bitrate: opts.bitrate_for(bw, bh) }).unwrap();
    let slot = FrameSlot::new();
    let stop = Arc::new(AtomicBool::new(false));
    // Pre-render: the pattern generator itself is not part of the cost.
    let src = spawn_test_pattern(slot.clone(), bw, bh, 60, stop.clone());
    let link = EncoderLink { tx: vc.v.tx.clone(), keyframe: vc.v.keyframe.clone(), codec: vc.v.codec.clone(), stats: vc.v.stats.clone() };
    let enc = spawn_encoder(slot, opts, link, None, stop.clone(), Box::new(|_| {})).unwrap();
    let rx = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut n = 0u64;
        let end = tokio::time::Instant::now() + Duration::from_secs(6);
        while let Ok(Ok((len, _))) = tokio::time::timeout_at(end, udp.recv_from(&mut buf)).await {
            n += len as u64;
        }
        n
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (c0, s0) = (cpu(), vc.v.stats.lock().unwrap().clone());
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (c1, s1) = (cpu(), vc.v.stats.lock().unwrap().clone());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = enc.join();
    let _ = src.join();
    let wire = rx.await.unwrap();
    let frames = s1.frames - s0.frames;
    let lat_avg = (s1.latency_sum - s0.latency_sum) / frames.max(1) as u32;
    let enc_avg = s1.encode_time_sum.saturating_sub(s0.encode_time_sum) / frames.max(1) as u32;
    eprintln!(
        "{} {}x{}: {frames} frames in 5 s ({:.1} fps), {:.2} Mbit/s, capture->wire avg {lat_avg:?} max {:?}, encode call avg {enc_avg:?}, CPU {:.1}% of one core (incl. test pattern + fake server), wire total {} KB",
        s1.encoder, s1.width, s1.height, frames as f64 / 5.0, (s1.bytes - s0.bytes) as f64 * 8.0 / 5.0 / 1e6, s1.latency_max, (c1 - c0).as_secs_f64() / 5.0 * 100.0, wire / 1024
    );
    assert!(frames > 250, "expected ~300 frames, got {frames}");
    assert_eq!((s1.drop_codec, s1.drop_transport, s1.drop_e2ee, s1.drop_no_slot), (0, 0, 0, 0), "frames dropped before the wire");
}
