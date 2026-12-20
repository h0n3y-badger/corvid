# corvid

A lean, private Discord client for Linux: Discord's web app in a small Rust
host on CEF (Chromium), with its own built-in mod layer. MIT (see
[License](#license)).

CEF is there for one reason: Discord voice/video requires DAVE end-to-end
encryption, which needs Chromium's WebRTC encoded transforms (WebKitGTK's are
unimplemented). Everything else is kept as small as possible.

## corvid-native (GPUI, no Chromium)

`corvid-native` is a second, fully native client: the UI is drawn on the GPU
with [GPUI](https://www.gpui.rs/), and Discord's gateway, REST API, voice
(Opus + DAVE end-to-end encryption), camera and screen share (Go Live,
hardware H.264/AV1 encode) are implemented in Rust. No web page runs. See
[docs/native.md](docs/native.md) for the design.

- Chat: servers, DMs, threads, forums, replies, forwards, reactions,
  stickers (incl. Lottie), custom emoji, markdown, search, pins, profiles
  (mutual servers/friends), message logger, inline images/GIFs/videos
  (libmpv) and YouTube/Twitch/Vimeo/Streamable embeds (yt-dlp).
- Login by QR code or password (+ MFA). The token is stored only in your
  Secret Service keyring (KWallet, GNOME Keyring, KeePassXC) or a
  passphrase-encrypted file (Argon2id + XChaCha20-Poly1305); refuse both and
  it lasts for the session only. Never plaintext, never in logs; the process
  is non-dumpable.
- It identifies as Discord's web client. A third-party client can still get
  an account flagged: use at your own risk.

Build and run (Rust toolchain pinned in `rust-toolchain.toml`; needs FFmpeg,
PipeWire, libpulse, Opus, Wayland or X11 dev libraries; libmpv and yt-dlp at
runtime for video):

```sh
cargo build --release -p corvid-native
target/release/corvid-native            # --help for flags
```

**Offline sandbox:** `corvid-native --debug` runs against a fake server
(servers, users, thousands of messages, simulated chatter) and never contacts
Discord or touches your stored login. F12 opens a control panel;
`--debug-cmd 'burst #general 100'` drives a running sandbox from a shell.
Use it to try features without risking your account.

## What you get

- **Voice, video, screen share** — Opus, VP8/VP9/AV1, DAVE; screen share via
  xdg-desktop-portal/PipeWire. Mic/camera permission is stored for Discord.
- **Fast** — usable ~1.5–2 s after launch (an Equicord-based build: ~4.2 s).
  The mod layer is ~100 KB of plain JS with no build step and costs nothing
  at startup beyond patching. A second launch just focuses the running window.
- **Light** — ~760 MB PSS for the whole process tree idle (Equicord-based build:
  ~1.1 GB): V8 optimizes for size (`host.compactHeap`, ~115 MB less for
  ~0.2 s slower startup; turn off in settings to trade back), audio service
  in-process, no spare renderer, no Chrome background services.
  `host.lowMemory` trims further. The mod layer remembers which Discord
  modules its patches hit per build, so patching costs ~15 ms after the
  first launch of a new Discord build (~40 ms then).
- **Videos and GIFs play** — the bundled CEF ("minimal" build) has no
  H.264/HEVC/AAC decoders, which is nearly every Discord video and every GIF
  from Tenor/Giphy/Klipy (served as MP4). corvid has ffmpeg convert those to
  WebM (AV1 via NVENC when available, else SVT-AV1/VP9; Opus audio) as the
  page requests them: clips and GIFs are ready in well under a second and
  seekable; long videos start streaming after 1.5 s and are seekable on
  replay. Results are cached in `~/.cache/corvid/media` (LRU, 1 GB). Only
  Discord's CDN/media proxy and Tenor/Giphy URLs are fetched; with a SOCKS
  `host.proxy` this is off (ffmpeg can't use it). `host.transcodeMedia: false`
  turns it off.
- **Fake nitro** (FakeNitro plugin, on by default) — emojis from any server
  (static + animated) in any channel, guild stickers in other servers (static,
  GIF; APNG converted to GIF), stream quality unlock, client themes, app icons,
  soundboard; fake links render as real emojis/stickers for you.
- **Message log** (MessageLogger plugin, on by default) — deleted messages
  stay in the chat where they were, tinted red with a "deleted" marker (hover
  it for the time; deletes that happened while corvid was closed say so), and
  their media goes greyscale until you hover it or it plays. Edits keep the
  previous versions above the current text. Survives restarts. Right-click a
  logged message → *Remove message history*; right-click a channel, thread or
  DM → *Clear message log*; corvid settings → MessageLogger shows cache stats
  and *Clear the whole message log*. Ignore rules (bots, yourself, webhooks,
  users/channels/servers) and limits are in its settings.
  - Stored in `~/.cache/corvid/message-log/` (`ch/<channel>.jsonl`): deleted
    messages and edit histories until you remove them, plus every message the
    client saw for `rememberSeenDays` (default 7) so deletes of messages that
    aren't loaded, and deletes/edits made while corvid was closed, can still
    be logged. Text is capped at 512 MB (oldest seen messages go first).
    `persist: false` keeps it in memory for the session only.
  - Media policy: **images** (attachments, embed images, stickers) are never
    downloaded, only their URL is kept, so a deleted image shows only as long
    as Discord's CDN still serves it. **Audio** and voice messages are
    downloaded when first seen (≤ `maxAudioMB`, 2 GB total, LRU with deleted
    messages' files kept longest) into `message-log/audio/` and played from
    there, also after a restart (m4a/aac through the transcoder). **Videos**
    (attachments, embed videos, GIFs) are cached for the current session only
    (`message-log/session-video/`, ≤ `maxVideoMB`, 2 GB total), so a video
    deleted while corvid runs keeps playing; the folder is emptied at startup
    and on exit, and after a restart a deleted video is just its URL again.
    Downloads only go to `cdn.discordapp.com` / `media.discordapp.net` /
    `images-ext-*.discordapp.net` over https, without redirects, through
    `host.proxy` like theme assets.
  - To clear it: the menu/settings actions above, or quit corvid and delete
    `~/.cache/corvid/message-log/`.
- **No ads** — uBlock Origin's filter lists (filters, badware, privacy, quick
  fixes, unbreak) plus EasyList/EasyPrivacy, matched by Brave's adblock-rust
  engine in the host. Ad and tracker requests from embeds and other web
  content are cancelled (or answered with uBO's harmless stand-ins), and
  framed pages such as YouTube embeds get uBO's scriptlets and element-hiding
  CSS ahead of their own scripts, which is what removes YouTube's video ads.
  Discord's own requests from Discord's page are never filtered. Lists are
  downloaded through `host.proxy` into `~/.cache/corvid/adblock/` and
  refreshed every 12 h; the compiled engine is cached there (loads in a few
  ms). The scriptlets (`adblock-resources.json`) come from uBO's latest
  release at install time. Your own filters, uBO syntax:
  `~/.config/corvid/adblock-filters.txt` (applied at the next start).
  `host.adblock: false` turns it off.
- **No Discord ads** (NoAds plugin + `host.blockPromotions`, both on by
  default) — no Quests, Orbs, Nitro/Shop/Quests entries in the DM list, gift
  button, Nitro and Server Boost settings pages, Nitro/boost upsells in
  pickers and profiles, promo banners, nag bars or trial/discount offers.
  Discord's ad endpoints (Quests and their ad decisions, Orbs, promotions,
  offers, upsell surveys, the ads API) are answered locally with empty
  answers, so Discord gets no ad requests from you; every promotional entry
  of Discord's dismissible-content system (~250 banners, tooltips and upsell
  popups) counts as already dismissed; the remaining entry points are hidden
  with CSS. Billing, Subscriptions and Gift Inventory stay.
- **Themes + custom CSS** — drop BetterDiscord-style `.css` files in
  `~/.config/corvid/themes/`, toggle them in settings; quick CSS in
  `~/.config/corvid/quick.css`. Both hot-reload on save. Remote `@import`s and
  images are fetched once by the host, cached, and inlined, so Discord's CSP
  doesn't block them and the page never talks to theme hosts.
  Expensive `:has()` rules on the app's outer containers are evaluated by
  corvid instead of Blink (same look, ~7 ms less per small page change).
- **Private**
  - NoTrack plugin: Discord analytics, metrics and Sentry are switched off in
    the page; the host also answers telemetry endpoints locally (204) as a
    backstop (`/api/*/science`, `/metrics`, `/rtc/quality-report`, Sentry,
    session-recording and ad-tracking hosts).
  - No crash reporter, no component updater, no Google services, no
    spellcheck dictionary downloads, `Accept-Language: en-US,en`.
  - Chromium's ad APIs are off (Topics, Protected Audience/FLEDGE, Attribution
    Reporting, Shared Storage, fenced frames). Embeds' cookies are
    partitioned under discord.com (no cross-site tracking) and deleted at
    every start, so YouTube & co. can't recognise you across sessions;
    Discord's own cookies stay.
  - WebRTC only uses the default route (no VPN/Yggdrasil/Docker addresses).
  - ClearURLs strips tracking parameters from links you send (built-in rules,
    no downloads). Optional: SilentTyping, AnonymiseFileNames.
  - Optional proxy (`host.proxy`, e.g. `socks5://127.0.0.1:9050`), with DNS
    through the proxy.

## Use

- Settings: **Ctrl+Shift+,** anywhere, or the "corvid" item in Discord's
  settings sidebar. Plugins, themes, custom CSS editor (live preview),
  privacy/performance options, relaunch.
- `corvid --help` for flags. `--remote-debugging-port=N` for DevTools.
- Data: `~/.config/corvid` (`settings.json`, `themes/`, `quick.css`,
  `profile/` = your login). Theme asset cache: `~/.cache/corvid`.

## Build / install

Needs Rust (2024 edition), node (patch check, uBO scriptlet conversion), ffmpeg at runtime (video/GIF
playback) and a CEF 156.0.26
linux64 distribution at `CEF_PATH` (cef-rs's `export-cef-dir` tool makes
one).

```sh
CEF_PATH=~/.local/share/cef scripts/install.sh   # tests, release build, install to ~/.local/opt/corvid
```

## Develop

- `js/core.js` — webpack hook, Vencord-syntax patcher (`\i`, `$self`,
  `#{intl::KEY}`), finders, plugin API. `js/plugins/*.js` — one plugin per file.
- `CORVID_JS_DIR=$PWD/js target/debug/corvid` loads JS from disk (no rebuild).
- `node tests/patch-check.mjs` — downloads Discord's current web build
  (cached in `target/discord-assets/`) and checks every plugin patch applies.
- `cargo test -p corvid-core` — host unit tests.
- Live, read-only checks in the real client (send nothing):
  `corvid --smoke-js=tests/live-plugins.js`, `tests/live-fakenitro.js`,
  `tests/live-settings-entry.js`; `tests/themes.sh`; `tests/has-watch.sh`; `tests/bench.sh`.
- `tests/adblock.sh [bin] [video ids]` — YouTube embeds framed by discord.com
  (scratch profile, no login), blocker off then on: ad keys in the player
  response, ad shown, playback. `tests/adblock-inject.sh` — the HTML
  rewriting against a local server (no `<script>`, late script, split tag
  under a nonce CSP). `tests/cookie-sweep.sh` — embed cookies are gone after
  a restart. `cargo test -p corvid-core --release real_lists --
  --ignored` with `CORVID_ADBLOCK_TEST_DIR` = real lists + resources.json.
- `tests/media.sh` — H.264/AAC samples from a local server: short clip
  (complete file + seek), long video (streamed), cached replay (seek).
- WebRTC probes on a Discord origin:
  `corvid --url=https://discord.com/robots.txt --smoke-js=tests/webrtc-loopback.js`.

## License

MIT ([LICENSE](LICENSE)), except `crates/corvid-core/src/themes.rs`, which
ports BetterDiscord's theme meta parser and stays Apache-2.0
([LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)).

The FakeNitro plugin is a clean-room implementation: written from a
behavioural spec by someone who hadn't seen any other client mod's FakeNitro
code, with every patch derived from Discord's own web build.

corvid is not affiliated with Discord. Client mods break Discord's Terms of
Service; use at your own risk.

Third-party code and data used by the ad blocker:

- [adblock-rust](https://github.com/brave/adblock-rust) (Brave), a Rust
  dependency used unmodified from crates.io, is MPL-2.0
  ([LICENSES/MPL-2.0.txt](LICENSES/MPL-2.0.txt)). MPL is per-file
  copyleft: it covers adblock-rust's files, not corvid's. If you distribute
  a corvid binary, include that license and point to adblock-rust's source
  (its crates.io/GitHub release is enough).
- The filter lists (uBlock Origin's: GPL-3.0; EasyList/EasyPrivacy: GPL-3.0
  or CC BY-SA 3.0) and uBlock Origin's scriptlets (GPL-3.0) are data that
  corvid downloads (lists) or install.sh converts (scriptlets) on your
  machine. None of it is compiled into corvid or kept in this repository.
  `scripts/ublock-resources.mjs` is corvid's own (MIT) converter.
- Its other new dependencies are MIT and/or Apache-2.0.

corvid-native's dependencies are MIT and/or Apache-2.0, except `hpke-rs`
(used by DAVE encryption) and `option-ext`, which are MPL-2.0 and used
unmodified from crates.io (same terms as adblock-rust above), and
`ffmpeg-next` (WTFPL). FFmpeg, PipeWire, libpulse and Opus are system
libraries linked at runtime and are not part of this repository.
