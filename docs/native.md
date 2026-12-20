# corvid native (GPUI)

Goal: render everything corvid can on the GPU with GPUI instead of
Chromium, near the quality of Discord's own native client. CEF stays only
where it must (captcha login fallback). Voice, camera and screen share
(Go Live) are native: see "Voice and video" below.

## Crates

| crate | owns | notes |
|---|---|---|
| `corvid-discord` | gateway, REST, store, permissions, markdown, login | identifies as the web client |
| `corvid-voice` | voice gateway, UDP/RTP, Opus, DAVE, mic + playback | own transport on davey 0.2 + discortp (songbird pins davey 0.1, see crate docs); PipeWire via libpulse |
| `corvid-native` | the GPUI app (binary `corvid-native`) | gpui 0.3 + gpui-component 1.0 |
| `corvid-core` | settings, msglog store, media transcode, … | shared with the CEF host |
| `corvid` | CEF host (web client) | web client (separate app) |

Contract between them: `corvid-discord/src/{model,store,event,client,auth,markdown}.rs`
and `corvid-voice/src/lib.rs`. Add to these freely; don't rename or remove
without updating every user.

## Threads

- GPUI main thread: UI. Reads `client.store().read()` while rendering;
  never holds the guard across an await.
- corvid-discord runtime: one tokio multi-thread runtime (2 workers) owned
  by the crate (`runtime()`), shared by the gateway, REST and login.
  `Client` methods are executor-agnostic futures (spawn + oneshot).
- corvid-voice: its own threads (audio I/O realtime thread + songbird).
- Events: `async_channel` → a GPUI task that coalesces and notifies views.

## Identity (user decision 2026-12-18: mimic the web client)

Same as the web build corvid's CEF host runs: Chrome 156 on Linux UA,
`X-Super-Properties` (base64 JSON: os Linux, browser Chrome, browser_version,
client_build_number from the live web build, release_channel stable,
client_launch_id, …), `X-Discord-Locale`, `X-Discord-Timezone`,
`Origin/Referer: https://discord.com`, gateway `?encoding=json&v=9&compress=zlib-stream`,
identify with the web client's `capabilities` and `client_state`. No
telemetry (/science) is sent, as corvid's NoTrack already does.

## Login

Native only: QR (remote auth) or email/password + TOTP. Captcha → "log in
with QR instead". The CEF profile is browser storage and is never read.

Token storage (user requirement 2026-12-18: "since this isn't a browser, make
sure whatever stores the auth is secure"): Secret Service keyring first,
else a passphrase-encrypted file (Argon2id + XChaCha20-Poly1305), else
session-only. Never plaintext on disk. No keyring → prompt to set one
up or use a passphrase; declining both → final warning that the login lasts
this session only. Zeroized in memory, redacted Debug,
sensitive header, never logged; `harden_process()` = non-dumpable, no cores.
See `corvid-discord/src/auth.rs`.

## Voice and video

`corvid-voice` runs voice gateway v8 + UDP (rtpsize AEAD) + DAVE itself.
Video rides the same connections:

- Capture: screen via the xdg-desktop-portal ScreenCast picker + a PipeWire
  stream (shared-memory RGB, cursor embedded), cameras as PipeWire
  `Video/Source` nodes. No DMA-BUF import (one copy per frame).
- Encode: ffmpeg `h264_nvenc` (`av1_nvenc` if the server picks AV1),
  libx264 fallback; low latency (no B-frames, CBR, IDR on PLI/FIR).
- RTP: H264 (single NAL / STAP-A / FU-A) and AV1 (aggregation header)
  packetization, playout-delay extension, retransmission history + RTX on
  NACK, sender reports; receive side reassembles, NACKs, PLIs.
- DAVE: frames are end-to-end encrypted with davey's codec-aware
  unencrypted ranges before packetization.
- Go Live: gateway op 18/19/20/22 (`corvid-discord/src/stream.rs`);
  STREAM_CREATE + STREAM_SERVER_UPDATE open a second voice connection
  (`VoiceHandle::connect_stream`, DAVE group = rtc_server_id - 1).
- UI: the call view (`ui/call.rs`) shows a tile grid / focused tile from
  one shared `FrameBoard`; Voice & Audio settings have a mic test with a
  draggable sensitivity marker, loopback, test sound and camera preview.

Payload shapes follow docs.discord.food and are tested against a local
fake voice server only.

## Mods, natively

| CEF plugin | native |
|---|---|
| FakeNitro | send transform: unusable emoji → emoji CDN link; render fake links as emoji |
| MessageLogger | store keeps deleted messages + edits (`LocalMeta`), persisted via corvid-core msglog |
| NoTrack | nothing to block: native never sends telemetry |
| NoAds | nothing to hide: native renders no promos |
| ClearURLs, SilentTyping, AnonymiseFileNames | send-path transforms |
| Themes (CSS) | native palette TOML (`<data_dir>/native-theme.toml`), Catppuccin Mocha default |
| Ad blocker | embeds aren't web pages natively; YouTube etc. open externally |
| Media transcode | images/GIF/WebP decode natively; video via ffmpeg → frames, or mpv |

## Build

`rust-toolchain.toml` pins 1.100.1 (gpui needs it).
`cargo build --release -p corvid-native`. CEF host as before
(`CEF_PATH=~/.local/share/cef`).
