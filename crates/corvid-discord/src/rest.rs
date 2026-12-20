//! REST: https://discord.com/api/v9 with the web client's headers, per-route
//! rate-limit buckets, global limits and 429 retries.
// SPDX-License-Identifier: MIT

use crate::auth::Token;
use crate::client::{Error, Result};
use crate::props::{API_BASE, Props, USER_AGENT};
use parking_lot::Mutex;
use reqwest::Method;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A file part of a multipart upload.
#[derive(Clone)]
pub(crate) struct FilePart {
    pub filename: String,
    pub bytes: Arc<[u8]>,
    pub content_type: Option<String>,
}

#[derive(Clone)]
pub(crate) enum Body {
    None,
    Json(Value),
    /// payload_json + files[n].
    Multipart(Value, Vec<FilePart>),
}

#[derive(Debug, Default)]
struct Bucket {
    remaining: u32,
    reset_at: Option<Instant>,
}

#[derive(Default)]
struct Limits {
    /// route key -> bucket hash (X-RateLimit-Bucket)
    routes: HashMap<String, String>,
    /// bucket hash + major parameter -> state
    buckets: HashMap<String, Bucket>,
    global_until: Option<Instant>,
}

pub(crate) struct Http {
    client: reqwest::Client,
    props: parking_lot::RwLock<Arc<Props>>,
    token: Option<Token>,
    limits: Mutex<Limits>,
    /// X-Fingerprint for unauthenticated (login) calls.
    pub fingerprint: Mutex<Option<String>>,
}

/// Raw response for callers that need the body of error statuses (login).
pub(crate) struct Raw {
    pub status: u16,
    pub body: Value,
}

/// reqwest client configured like Chrome (UA, compression), optional proxy.
pub(crate) fn build_client(proxy: &str) -> std::result::Result<reqwest::Client, String> {
    if crate::offline::refuse("an HTTP client") {
        return Err(crate::offline::REFUSED.into());
    }
    crate::runtime::install_crypto_provider();
    let mut b = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .pool_idle_timeout(Duration::from_secs(90))
        .https_only(true)
        .no_proxy();
    if !proxy.trim().is_empty() {
        // Never log the proxy URL: it may carry credentials.
        let p = reqwest::Proxy::all(proxy.trim()).map_err(|_| "invalid proxy URL".to_owned())?;
        b = b.proxy(p);
    }
    b.build().map_err(|e| format!("http client: {e}"))
}

/// "GET /channels/1/messages/2" -> "GET /channels/1/messages/:id" (the
/// major parameter — channel/guild/webhook id — stays).
pub(crate) fn route_key(method: &Method, path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    let mut out = String::with_capacity(path.len() + 8);
    out.push_str(method.as_str());
    out.push(' ');
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut i = 0;
    while i < segs.len() {
        let s = segs[i];
        out.push('/');
        if s == "reactions" {
            out.push_str("reactions/*");
            break;
        }
        let major = i == 1 && matches!(segs[0], "channels" | "guilds" | "webhooks");
        if !major && s.bytes().all(|c| c.is_ascii_digit()) && !s.is_empty() {
            out.push_str(":id");
        } else {
            out.push_str(s);
        }
        i += 1;
    }
    out
}

fn major_of(path: &str) -> &str {
    let mut it = path.split('/').filter(|s| !s.is_empty());
    match (it.next(), it.next()) {
        (Some("channels" | "guilds" | "webhooks"), Some(id)) => id.split('?').next().unwrap_or(id),
        _ => "",
    }
}

fn header_f64(h: &HeaderMap, k: &str) -> Option<f64> {
    h.get(k)?.to_str().ok()?.parse().ok()
}

impl Http {
    pub fn new(client: reqwest::Client, props: Arc<Props>, token: Option<Token>) -> Self {
        Http { client, props: parking_lot::RwLock::new(props), token, limits: Mutex::new(Limits::default()), fingerprint: Mutex::new(None) }
    }

    pub fn client(&self) -> reqwest::Client {
        self.client.clone()
    }

    pub fn props(&self) -> Arc<Props> {
        self.props.read().clone()
    }

    pub fn set_props(&self, p: Arc<Props>) {
        *self.props.write() = p;
    }

    fn headers(&self, method: &Method, json: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in self.props().api_headers(*method != Method::GET && *method != Method::HEAD) {
            if let Ok(v) = HeaderValue::from_str(&v) {
                h.insert(HeaderName::from_static(k), v);
            }
        }
        if let Some(t) = &self.token
            && let Ok(mut v) = HeaderValue::from_str(t.expose())
        {
            v.set_sensitive(true);
            h.insert(reqwest::header::AUTHORIZATION, v);
        } else if let Some(fp) = self.fingerprint.lock().as_deref()
            && let Ok(v) = HeaderValue::from_str(fp)
        {
            h.insert(HeaderName::from_static("x-fingerprint"), v);
        }
        if json {
            h.insert(reqwest::header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        h
    }

    /// Wait out the global limit and this route's bucket.
    async fn wait_turn(&self, route: &str, major: &str) {
        loop {
            let wait = {
                let mut l = self.limits.lock();
                let now = Instant::now();
                let mut wait = l.global_until.filter(|t| *t > now).map(|t| t - now);
                if wait.is_none()
                    && let Some(bucket) = l.routes.get(route).cloned()
                {
                    let key = format!("{bucket}:{major}");
                    if let Some(b) = l.buckets.get_mut(&key) {
                        match b.reset_at {
                            Some(r) if r <= now => {
                                b.reset_at = None;
                                b.remaining = 1;
                            }
                            Some(r) if b.remaining == 0 => wait = Some(r - now),
                            _ => {}
                        }
                        if wait.is_none() && b.remaining > 0 {
                            // reserve a slot so concurrent calls queue up
                            b.remaining -= 1;
                        }
                    }
                }
                wait
            };
            match wait {
                Some(d) => tokio::time::sleep(d.min(Duration::from_secs(60))).await,
                None => return,
            }
        }
    }

    fn record_limits(&self, route: &str, major: &str, h: &HeaderMap) {
        let Some(bucket) = h.get("x-ratelimit-bucket").and_then(|v| v.to_str().ok()) else { return };
        let mut l = self.limits.lock();
        l.routes.insert(route.to_owned(), bucket.to_owned());
        let key = format!("{bucket}:{major}");
        let b = l.buckets.entry(key).or_default();
        if let Some(rem) = header_f64(h, "x-ratelimit-remaining") {
            b.remaining = rem as u32;
        }
        if let Some(after) = header_f64(h, "x-ratelimit-reset-after") {
            b.reset_at = Some(Instant::now() + Duration::from_secs_f64(after.max(0.0)));
        }
    }

    fn build(&self, method: &Method, path: &str, body: &Body) -> reqwest::RequestBuilder {
        let url = format!("{API_BASE}{path}");
        let rb = self.client.request(method.clone(), url);
        match body {
            Body::None => rb.headers(self.headers(method, false)),
            Body::Json(v) => rb.headers(self.headers(method, true)).body(serde_json::to_vec(v).unwrap_or_default()),
            Body::Multipart(payload, files) => {
                let mut form = reqwest::multipart::Form::new().text("payload_json", payload.to_string());
                for (i, f) in files.iter().enumerate() {
                    let mut part = reqwest::multipart::Part::bytes(f.bytes.to_vec()).file_name(f.filename.clone());
                    if let Some(ct) = &f.content_type
                        && let Ok(p) = part.mime_str(ct)
                    {
                        part = p;
                    } else {
                        part = reqwest::multipart::Part::bytes(f.bytes.to_vec()).file_name(f.filename.clone());
                    }
                    form = form.part(format!("files[{i}]"), part);
                }
                rb.headers(self.headers(method, false)).multipart(form)
            }
        }
    }

    /// Send with rate limiting and 429/5xx retries; returns status + JSON.
    pub async fn raw(&self, method: Method, path: &str, body: Body) -> Result<Raw> {
        let route = route_key(&method, path);
        let major = major_of(path).to_owned();
        let mut server_errors = 0;
        for _attempt in 0..6 {
            self.wait_turn(&route, &major).await;
            let resp = self.build(&method, path, &body).send().await.map_err(|e| Error::Network(redact(&e)))?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            self.record_limits(&route, &major, &headers);
            let bytes = resp.bytes().await.map_err(|e| Error::Network(redact(&e)))?;
            let json: Value = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap_or(Value::Null) };
            if status == 429 {
                let retry = json
                    .get("retry_after")
                    .and_then(Value::as_f64)
                    .or_else(|| header_f64(&headers, "retry-after"))
                    .unwrap_or(1.0);
                let global = json.get("global").and_then(Value::as_bool).unwrap_or(false)
                    || headers.get("x-ratelimit-global").is_some();
                if global {
                    self.limits.lock().global_until = Some(Instant::now() + Duration::from_secs_f64(retry));
                }
                if retry > 30.0 {
                    return Err(Error::RateLimited(retry));
                }
                log::debug!("429 on {route}, retry in {retry:.2}s (global {global})");
                tokio::time::sleep(Duration::from_secs_f64(retry.max(0.05))).await;
                continue;
            }
            if status >= 500 && server_errors < 2 && (method == Method::GET || method == Method::PUT || method == Method::DELETE) {
                server_errors += 1;
                tokio::time::sleep(Duration::from_millis(500 * server_errors)).await;
                continue;
            }
            return Ok(Raw { status, body: json });
        }
        Err(Error::RateLimited(1.0))
    }

    pub async fn request(&self, method: Method, path: &str, body: Body) -> Result<Value> {
        let r = self.raw(method, path, body).await?;
        map_status(r)
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path, Body::None).await
    }
}

pub(crate) fn map_status(r: Raw) -> Result<Value> {
    match r.status {
        200..=299 => Ok(r.body),
        401 => Err(Error::Unauthorized),
        403 => {
            let code = r.body.get("code").and_then(Value::as_u64).unwrap_or(0);
            if code == 50013 || code == 50001 || code == 0 {
                Err(Error::Forbidden)
            } else {
                Err(api_error(&r.body, r.status))
            }
        }
        404 => Err(Error::NotFound),
        s => Err(api_error(&r.body, s)),
    }
}

fn api_error(body: &Value, status: u16) -> Error {
    let code = body.get("code").and_then(Value::as_u64).unwrap_or(u64::from(status));
    let message = body.get("message").and_then(Value::as_str).unwrap_or("request failed").to_owned();
    Error::Api { code, message }
}

/// reqwest errors can embed the URL; ours never contain secrets, but the
/// proxy URL might. Keep the kind only.
fn redact(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "couldn't connect".into()
    } else if e.is_request() {
        "request failed".into()
    } else if e.is_decode() || e.is_body() {
        "bad response body".into()
    } else {
        "network error".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_keys() {
        assert_eq!(route_key(&Method::GET, "/channels/1/messages?limit=50"), "GET /channels/1/messages");
        assert_eq!(route_key(&Method::PATCH, "/channels/1/messages/22"), "PATCH /channels/1/messages/:id");
        assert_eq!(
            route_key(&Method::PUT, "/channels/1/messages/22/reactions/%F0%9F%91%8D/@me"),
            "PUT /channels/1/messages/:id/reactions/*"
        );
        assert_eq!(route_key(&Method::GET, "/users/5/profile"), "GET /users/:id/profile");
        assert_eq!(major_of("/guilds/9/messages/search?x=1"), "9");
        assert_eq!(major_of("/users/@me"), "");
    }

    #[test]
    fn status_mapping() {
        assert!(matches!(map_status(Raw { status: 401, body: Value::Null }), Err(Error::Unauthorized)));
        assert!(matches!(map_status(Raw { status: 404, body: Value::Null }), Err(Error::NotFound)));
        let e = map_status(Raw { status: 400, body: serde_json::json!({"code": 50035, "message": "Invalid Form Body"}) });
        assert!(matches!(e, Err(Error::Api { code: 50035, .. })));
        assert!(matches!(map_status(Raw { status: 204, body: Value::Null }), Ok(Value::Null)));
    }

    #[test]
    fn auth_header_is_sensitive() {
        let props = Arc::new(Props::new(1, "en-US"));
        let http = Http::new(build_client("").unwrap(), props, Some(Token::new("secret-token".into())));
        let h = http.headers(&Method::POST, true);
        let v = h.get(reqwest::header::AUTHORIZATION).unwrap();
        assert!(v.is_sensitive());
        assert!(!format!("{h:?}").contains("secret-token"));
        assert_eq!(h.get("origin").unwrap(), "https://discord.com");
        assert!(http.headers(&Method::GET, false).get("origin").is_none());
    }

    #[test]
    fn bad_proxy_fails_closed() {
        assert!(build_client("not a url ::").is_err());
        assert!(build_client("socks5h://127.0.0.1:9050").is_ok());
    }
}
