//! Network-level privacy: requests that are answered locally with an empty
//! 204 instead of leaving the machine. Called for every request on CEF's IO
//! thread, so it must stay cheap: no allocation beyond URL parsing.

/// Hosts whose every request is telemetry.
const BLOCKED_HOSTS: &[&str] = &[
    "sentry.io",                      // + subdomains (o64374.ingest.sentry.io)
    "meticulous-ingest.discord.tools", // session recording
    "client-analytics.braintreegateway.com",
    "litix.io", // Mux video analytics
    "google-analytics.com",
    "googletagmanager.com",
    "doubleclick.net",
    "hotjar.com",
];

/// Path prefixes (after `/api` and an optional `/vN`) on Discord API hosts.
const BLOCKED_API: &[&str] = &[
    "/science",                // analytics events
    "/track",                  // legacy analytics
    "/metrics",                // client metrics
    "/rtc/quality-report",     // voice/video quality telemetry
    "/promotions/ack",         // ad impressions
];

const DISCORD_HOSTS: &[&str] = &[
    "discord.com",
    "ptb.discord.com",
    "canary.discord.com",
    "discordapp.com",
    "ptb.discordapp.com",
    "canary.discordapp.com",
];

fn host_matches(host: &str, base: &str) -> bool {
    host == base || (host.len() > base.len() && host.ends_with(base) && host.as_bytes()[host.len() - base.len() - 1] == b'.')
}

/// True if this request is telemetry corvid answers locally.
pub fn is_telemetry(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if !matches!(u.scheme(), "https" | "http" | "wss") {
        return false;
    }
    let Some(host) = u.host_str() else { return false };
    // "discord.com." is the same host to DNS and the browser, but not to `==`.
    let host = host.strip_suffix('.').unwrap_or(host);
    if BLOCKED_HOSTS.iter().any(|b| host_matches(host, b)) {
        return true;
    }
    if !DISCORD_HOSTS.contains(&host) {
        return false;
    }
    let path = u.path();
    if path.starts_with("/error-reporting-proxy") {
        return true;
    }
    let Some(rest) = path.strip_prefix("/api") else { return false };
    // optional /v9 etc.
    let rest = match rest.strip_prefix("/v") {
        Some(r) => r.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => rest,
    };
    BLOCKED_API
        .iter()
        .any(|p| rest.starts_with(p) && matches!(rest.as_bytes().get(p.len()), None | Some(b'/' | b'?')))
}

/// A local answer for one of Discord's advertising endpoints.
#[derive(Debug, PartialEq)]
pub struct PromoReply {
    pub status: u16,
    /// JSON body ("" for 204).
    pub body: &'static str,
}

const NOT_FOUND: PromoReply = PromoReply { status: 404, body: r#"{"message":"404: Not Found","code":0}"# };
const fn ok(body: &'static str) -> Option<PromoReply> {
    Some(PromoReply { status: 200, body })
}

/// Discord's advertising endpoints (Quests and their ad decisions, Orbs,
/// promotions, Nitro trial/discount offers, upsell surveys, referral
/// upsells, the ads API), answered locally: GETs that the client parses get
/// a valid empty answer ("no quests", "no offer"), the rest a 404, which the
/// client treats as "nothing there". The ad-decision requests carry
/// client_ad_session_id / heartbeat session ids, so they never leave either.
/// Every caller in Discord's build wraps these in try/catch (checked
/// 2026-11-29, build 681709).
pub fn promo_reply(url: &str, method: &str) -> Option<PromoReply> {
    let u = url::Url::parse(url).ok()?;
    if u.scheme() != "https" {
        return None;
    }
    let host = u.host_str()?;
    if !DISCORD_HOSTS.contains(&host.strip_suffix('.').unwrap_or(host)) {
        return None;
    }
    let rest = u.path().strip_prefix("/api")?;
    let rest = match rest.strip_prefix("/v") {
        Some(r) => r.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => rest,
    };
    let rest = rest.trim_end_matches('/');
    let get = method.eq_ignore_ascii_case("GET");
    let under = |p: &str| rest == p || rest.strip_prefix(p).is_some_and(|r| r.starts_with('/'));
    match rest {
        "/quests/@me" if get => {
            return ok(r#"{"quests":[],"excluded_quests":[],"quest_enrollment_blocked_until":null,"quest_access_suspended_until":null}"#);
        }
        "/quests/@me/claimed" if get => return ok(r#"{"quests":[]}"#),
        "/quests/decision" if get => return ok("{}"),
        "/quests/get-decisions" if get => return ok(r#"{"decisions":[]}"#),
        "/quests/earned-decision" if get => return ok(r#"{"quests":{},"response_ttl_seconds":86400}"#),
        "/promotions" | "/users/@me/outbound-promotions/codes" | "/storefront/promotions" if get => return ok("[]"),
        "/users/@me/virtual-currency/balance" if get => return ok(r#"{"balance":0}"#),
        "/users/@me/billing/nitro-affinity" if get => return ok("[]"),
        "/users/@me/billing/churn-user-offer" => return ok(r#"{"offer":null}"#),
        "/users/@me/billing/user-offer" if !get => return ok(r#"{"user_trial_offer":null,"user_discount_offer":null}"#),
        "/users/@me/survey" if get => return ok(r#"{"survey":null}"#),
        "/users/@me/referrals/eligibility" if get => {
            return ok(r#"{"referrals_remaining":0,"sent_user_ids":[],"recipient_status":{},"refresh_at":null}"#);
        }
        "/users/@me/embedded-survey/action" => return Some(PromoReply { status: 204, body: "" }),
        _ => {}
    }
    let blocked = [
        "/quests",
        "/ads",
        "/promotions",
        "/users/@me/virtual-currency",
        "/users/@me/billing/user-offer",
        "/users/@me/billing/user-trial-offer",
        "/users/@me/billing/localized-pricing-promo",
        "/users/@me/collectibles-marketing",
        "/users/@me/referrals",
        "/users/@me/contextual-referral-upsell-dismissals",
        "/users/@me/embedded-survey",
        "/users/@me/outbound-promotions",
        "/user-offers",
        "/storefront/promotions",
    ];
    blocked.iter().any(|p| under(p)).then_some(NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_telemetry() {
        for u in [
            "https://discord.com/api/v9/science",
            "https://discord.com/api/v10/science",
            "https://discord.com/api/science",
            "https://discord.com/api/v9/metrics/v2",
            "https://discord.com/api/v9/rtc/quality-report",
            "https://o64374.ingest.sentry.io/api/5441894/security/?sentry_key=x",
            "https://discord.com/error-reporting-proxy/web",
            "https://meticulous-ingest.discord.tools/x",
            "https://ptb.discord.com/api/v9/track",
            // trailing-dot FQDNs and the legacy discordapp.com channels
            "https://discord.com./api/v9/science",
            "https://DISCORD.COM./api/v9/science",
            "https://o1.ingest.sentry.io./api/1/envelope/",
            "https://canary.discord.com./error-reporting-proxy/web",
            "https://ptb.discordapp.com/api/v9/science",
            "https://canary.discordapp.com/api/v9/metrics",
            "https://discordapp.com./api/track",
        ] {
            assert!(is_telemetry(u), "{u}");
        }
    }

    #[test]
    fn keeps_real_traffic() {
        for u in [
            "https://discord.com/api/v9/channels/1/messages",
            "https://discord.com/api/v9/sciencefair", // not a prefix match
            "https://discord.com/assets/web.abc.js",
            "https://cdn.discordapp.com/emojis/1.webp",
            "https://notsentry.io/x",
            "https://evil.com/api/v9/science", // not Discord; irrelevant but not ours to block
            "wss://gateway.discord.gg/?v=9",
            "https://hcaptcha.com/1/api.js",
            "https://discord.com./api/v9/channels/1/messages",
            "https://evil.com./api/v9/science",
        ] {
            assert!(!is_telemetry(u), "{u}");
        }
    }
}

#[cfg(test)]
mod promo_tests {
    use super::*;

    #[test]
    fn promo_endpoints() {
        let r = promo_reply("https://discord.com/api/v9/quests/@me", "GET").unwrap();
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_str(r.body).unwrap();
        assert_eq!(v["quests"], serde_json::json!([]));
        assert_eq!(promo_reply("https://discord.com/api/v9/quests/decision?placement=1", "GET").unwrap().body, "{}");
        assert_eq!(promo_reply("https://ptb.discord.com/api/v10/quests/123/enroll", "POST").unwrap().status, 404);
        assert_eq!(promo_reply("https://discord.com/api/v9/users/@me/virtual-currency/balance", "GET").unwrap().body, r#"{"balance":0}"#);
        assert_eq!(promo_reply("https://discord.com/api/v9/users/@me/billing/user-offer", "POST").unwrap().status, 200);
        assert_eq!(promo_reply("https://discord.com/api/v9/users/@me/billing/user-trial-offer", "GET").unwrap().status, 404);
        assert_eq!(promo_reply("https://discord.com/api/v9/ads/creatives/preview/delivery-state", "GET").unwrap().status, 404);
        assert_eq!(promo_reply("https://discord.com./api/v9/promotions?locale=en-US", "GET").unwrap().body, "[]");
        // every stub is valid JSON
        for u in ["quests/@me", "quests/@me/claimed", "quests/get-decisions", "quests/earned-decision", "users/@me/survey",
                  "users/@me/referrals/eligibility", "users/@me/billing/churn-user-offer", "users/@me/billing/nitro-affinity"] {
            let r = promo_reply(&format!("https://discord.com/api/v9/{u}"), "GET").unwrap();
            serde_json::from_str::<serde_json::Value>(r.body).unwrap_or_else(|e| panic!("{u}: {e}"));
        }
    }

    #[test]
    fn real_traffic_untouched() {
        for (u, m) in [
            ("https://discord.com/api/v9/users/@me", "GET"),
            ("https://discord.com/api/v9/users/@me/billing/subscriptions", "GET"),
            ("https://discord.com/api/v9/users/@me/billing/payment-sources", "GET"),
            ("https://discord.com/api/v9/users/@me/entitlements/gifts", "GET"),
            ("https://discord.com/api/v9/channels/1/messages", "POST"),
            ("https://discord.com/api/v9/questsfoo", "GET"),
            ("https://discord.com/api/v9/users/@me/referrals-foo", "GET"),
            ("https://evil.example/api/v9/quests/@me", "GET"),
            ("https://cdn.discordapp.com/quests/1/asset.png", "GET"),
            ("https://discord.com/quests/123", "GET"), // the web page, not the API
        ] {
            assert_eq!(promo_reply(u, m), None, "{u}");
        }
    }
}
