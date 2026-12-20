//! WebSocket connections (gateway, remote auth) with Chrome's handshake
//! headers, rustls, and the configured proxy (SOCKS5/SOCKS5h or HTTP
//! CONNECT; tungstenite has no proxy support of its own).
// SPDX-License-Identifier: MIT

use crate::props::Props;
use base64::Engine;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

pub(crate) type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls_platform_verifier::BuilderVerifierExt;
    crate::runtime::install_crypto_provider();
    let mut cfg = rustls::ClientConfig::builder()
        .with_platform_verifier()
        .map_err(|e| format!("tls: {e}"))?
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Connect to `url` (wss:// or, for tests, ws://).
pub(crate) async fn connect(url: &str, props: &Props, proxy: &str) -> Result<Ws, String> {
    if crate::offline::refuse("a WebSocket connection") {
        return Err(crate::offline::REFUSED.into());
    }
    let mut req = url.into_client_request().map_err(|e| format!("bad url: {e}"))?;
    for (k, v) in props.websocket_headers() {
        if let Ok(v) = HeaderValue::from_str(&v) {
            req.headers_mut().insert(k, v);
        }
    }
    let uri = req.uri().clone();
    let host = uri.host().ok_or("no host")?.to_owned();
    let tls = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let stream = if proxy.trim().is_empty() {
        TcpStream::connect((host.as_str(), port)).await.map_err(|e| format!("connect: {}", e.kind()))?
    } else {
        via_proxy(proxy.trim(), &host, port).await?
    };
    let _ = stream.set_nodelay(true);
    let connector = if tls { Connector::Rustls(tls_config()?) } else { Connector::Plain };
    let cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(256 << 20))
        .max_frame_size(Some(64 << 20));
    let (ws, _resp) = tokio_tungstenite::client_async_tls_with_config(req, stream, Some(cfg), Some(connector))
        .await
        .map_err(|e| format!("websocket: {e}"))?;
    Ok(ws)
}

async fn via_proxy(proxy: &str, host: &str, port: u16) -> Result<TcpStream, String> {
    let url = reqwest::Url::parse(proxy).map_err(|_| "invalid proxy URL".to_owned())?;
    let phost = url.host_str().ok_or("invalid proxy URL")?.to_owned();
    let user = percent_encoding::percent_decode_str(url.username()).decode_utf8_lossy().into_owned();
    let pass = url.password().map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy().into_owned());
    match url.scheme() {
        "socks5" | "socks5h" => {
            let pport = url.port().unwrap_or(1080);
            let s = TcpStream::connect((phost.as_str(), pport)).await.map_err(|e| format!("proxy connect: {}", e.kind()))?;
            socks5_connect(s, host, port, (!user.is_empty()).then_some((user.as_str(), pass.as_deref().unwrap_or("")))).await
        }
        "http" => {
            let pport = url.port().unwrap_or(8080);
            let s = TcpStream::connect((phost.as_str(), pport)).await.map_err(|e| format!("proxy connect: {}", e.kind()))?;
            http_connect(s, host, port, (!user.is_empty()).then_some((user.as_str(), pass.as_deref().unwrap_or("")))).await
        }
        _ => Err("unsupported proxy scheme (use socks5h:// or http://)".into()),
    }
}

/// SOCKS5 CONNECT by domain name (the proxy resolves it: no local DNS leak).
pub(crate) async fn socks5_connect(mut s: TcpStream, host: &str, port: u16, auth: Option<(&str, &str)>) -> Result<TcpStream, String> {
    let e = |_| "socks5 proxy: connection failed".to_owned();
    let methods: &[u8] = if auth.is_some() { &[0x00, 0x02] } else { &[0x00] };
    let mut hello = vec![5, methods.len() as u8];
    hello.extend_from_slice(methods);
    s.write_all(&hello).await.map_err(e)?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r).await.map_err(e)?;
    if r[0] != 5 {
        return Err("socks5 proxy: bad reply".into());
    }
    match r[1] {
        0x00 => {}
        0x02 => {
            let (u, p) = auth.ok_or("socks5 proxy wants a password")?;
            if u.len() > 255 || p.len() > 255 {
                return Err("socks5 proxy: credentials too long".into());
            }
            let mut m = vec![1, u.len() as u8];
            m.extend_from_slice(u.as_bytes());
            m.push(p.len() as u8);
            m.extend_from_slice(p.as_bytes());
            s.write_all(&m).await.map_err(e)?;
            s.read_exact(&mut r).await.map_err(e)?;
            if r[1] != 0 {
                return Err("socks5 proxy: authentication failed".into());
            }
        }
        _ => return Err("socks5 proxy: no acceptable auth method".into()),
    }
    if host.len() > 255 {
        return Err("socks5 proxy: host too long".into());
    }
    let mut req = vec![5, 1, 0, 3, host.len() as u8];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await.map_err(e)?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await.map_err(e)?;
    if head[1] != 0 {
        return Err(format!("socks5 proxy: connect refused (code {})", head[1]));
    }
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await.map_err(e)?;
            l[0] as usize
        }
        _ => return Err("socks5 proxy: bad address type".into()),
    };
    let mut rest = vec![0u8; skip + 2];
    s.read_exact(&mut rest).await.map_err(e)?;
    Ok(s)
}

async fn http_connect(mut s: TcpStream, host: &str, port: u16, auth: Option<(&str, &str)>) -> Result<TcpStream, String> {
    let e = |_| "http proxy: connection failed".to_owned();
    let mut req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if let Some((u, p)) = auth {
        let cred = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        req.push_str(&format!("Proxy-Authorization: Basic {cred}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.map_err(e)?;
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() > 8192 {
            return Err("http proxy: reply too long".into());
        }
        s.read_exact(&mut b).await.map_err(e)?;
        buf.push(b[0]);
    }
    let line = String::from_utf8_lossy(&buf);
    let status = line.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!("http proxy: CONNECT failed ({status})"));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn socks5_handshake_with_auth() {
        crate::util::block_on(crate::runtime::run(async {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                let mut b = [0u8; 4];
                s.read_exact(&mut b).await.unwrap();
                assert_eq!(b, [5, 2, 0, 2]);
                s.write_all(&[5, 2]).await.unwrap();
                let mut a = [0u8; 2];
                s.read_exact(&mut a).await.unwrap();
                let mut u = vec![0u8; a[1] as usize];
                s.read_exact(&mut u).await.unwrap();
                let mut pl = [0u8; 1];
                s.read_exact(&mut pl).await.unwrap();
                let mut p = vec![0u8; pl[0] as usize];
                s.read_exact(&mut p).await.unwrap();
                assert_eq!((u.as_slice(), p.as_slice()), (&b"u"[..], &b"p"[..]));
                s.write_all(&[1, 0]).await.unwrap();
                let mut h = [0u8; 5];
                s.read_exact(&mut h).await.unwrap();
                assert_eq!(&h[..4], &[5, 1, 0, 3]);
                let mut host = vec![0u8; h[4] as usize + 2];
                s.read_exact(&mut host).await.unwrap();
                assert_eq!(&host[..host.len() - 2], b"gateway.discord.gg");
                assert_eq!(&host[host.len() - 2..], &443u16.to_be_bytes());
                s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            });
            let s = TcpStream::connect(addr).await.unwrap();
            socks5_connect(s, "gateway.discord.gg", 443, Some(("u", "p"))).await.unwrap();
            server.await.unwrap();
        }))
        .unwrap();
    }
}
