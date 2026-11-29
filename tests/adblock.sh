#!/bin/bash
# Live ad blocker test: YouTube embeds framed by discord.com, with the blocker
# on and off, in a scratch profile (no login; your own session is untouched).
#   tests/adblock.sh [binary] [video ids...]   (GUI on workspace 4)
# Env: CORVID_ADBLOCK_RESOURCES (uBO resources.json; default next to the
# binary), ADBLOCK_LISTS (dir of pre-downloaded lists to seed the cache).
set -eu
bin=$(readlink -f "${1:-target/debug/corvid}")
shift || true
videos=("${@:-dQw4w9WgXcQ}")
here=$(cd "$(dirname "$0")" && pwd)
port=9339

run() { # mode video
    local data cache
    data=$(mktemp -d) cache=$(mktemp -d)
    mkdir -p "$cache/corvid/adblock"
    [[ -n ${ADBLOCK_LISTS:-} ]] && cp "$ADBLOCK_LISTS"/*.txt "$cache/corvid/adblock/"
    [[ $1 == off ]] && echo '{"host":{"adblock":false}}' >| "$data/settings.json"
    ( sleep 0.3; for i in $(seq 50); do hyprctl dispatch 'hl.dsp.window.move({ workspace = "4", follow = false, window = "class:corvid" })' >/dev/null 2>&1; sleep 0.1; done ) &
    CORVID_DATA_DIR=$data XDG_CACHE_HOME=$cache RUST_LOG=${RUST_LOG:-info} \
        "$bin" --new-instance --url=https://discord.com/login --remote-debugging-port=$port >"$data/log" 2>&1 &
    local pid=$!
    for _ in $(seq 60); do curl -sf "http://127.0.0.1:$port/json" | grep -q discord.com && break; sleep 0.5; done
    sleep 3 # lists compile in the background on a fresh cache
    echo "[$1] $(node "$here/cdp-adblock-yt.mjs" $port "$2" "${SECS:-25}")"
    kill $pid 2>/dev/null; wait $pid 2>/dev/null || true
    grep -E "adblock" "$data/log" | grep -v "^$" | sed 's/^/    /' | head -${LOGLINES:-8}
}

for v in "${videos[@]}"; do
    run off "$v"
    run on "$v"
done
