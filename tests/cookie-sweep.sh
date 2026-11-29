#!/bin/bash
# Embed cookies don't outlive a session: load a YouTube embed (sets
# youtube.com cookies, partitioned under discord.com), restart corvid on the
# same scratch profile, and list the cookie jar again.
#   tests/cookie-sweep.sh [binary]   (GUI on workspace 4; no login)
set -u
bin=$(readlink -f "${1:-target/debug/corvid}")
here=$(cd "$(dirname "$0")" && pwd)
port=9342
d=$(mktemp -d)
mkdir -p "$d/data" "$d/cache/corvid/adblock"
[[ -n ${ADBLOCK_LISTS:-} ]] && cp "$ADBLOCK_LISTS"/*.txt "$d/cache/corvid/adblock/"

jar() {
    node -e '
const port = process.argv[1];
(async () => {
  const v = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
  const ws = new WebSocket(v.webSocketDebuggerUrl);
  await new Promise(r => ws.addEventListener("open", r));
  ws.send(JSON.stringify({ id: 1, method: "Storage.getCookies" }));
  ws.addEventListener("message", e => { const m = JSON.parse(e.data); if (m.id === 1) { console.log(m.result.cookies.map(c => c.domain + ":" + c.name).join(" ")); process.exit(0); } });
})();' "$port"
}

start() {
    ( sleep 0.3; for i in $(seq 50); do hyprctl dispatch 'hl.dsp.window.move({ workspace = "4", follow = false, window = "class:corvid" })' >/dev/null 2>&1; sleep 0.1; done ) &
    CORVID_DATA_DIR=$d/data XDG_CACHE_HOME=$d/cache RUST_LOG=info \
        "$bin" --new-instance --url=https://discord.com/login --remote-debugging-port=$port >>"$d/log" 2>&1 &
    pid=$!
    for _ in $(seq 60); do curl -sf "http://127.0.0.1:$port/json" | grep -q discord.com && break; sleep 0.5; done
    sleep 3
}

start
node "$here/cdp-adblock-yt.mjs" $port dQw4w9WgXcQ 6 >/dev/null
echo "session 1 jar: $(jar)"
kill $pid; wait $pid 2>/dev/null
start
echo "session 2 jar: $(jar)"
kill $pid; wait $pid 2>/dev/null
grep "cookies:" "$d/log"
