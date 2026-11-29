#!/bin/bash
# Ad blocker HTML rewriting against a local server (tests/cdp-adblock-inject.mjs).
#   tests/adblock-inject.sh [binary]   (GUI on workspace 4; scratch dirs)
# Lists: ADBLOCK_LISTS (dir of pre-downloaded lists), else corvid fetches them.
set -eu
bin=$(readlink -f "${1:-target/debug/corvid}")
here=$(cd "$(dirname "$0")" && pwd)
port=9340
data=$(mktemp -d) cache=$(mktemp -d)
mkdir -p "$cache/corvid/adblock"
[[ -n ${ADBLOCK_LISTS:-} ]] && cp "$ADBLOCK_LISTS"/*.txt "$cache/corvid/adblock/"
# Rules for the local test host, as the user's own filters: a hide rule and a
# scriptlet (set-constant), so both halves of the injection are visible.
printf '%s\n' "127.0.0.1##.adbox" "127.0.0.1##+js(set, corvidAdblockTest, true)" >| "$data/adblock-filters.txt"
( sleep 0.3; for i in $(seq 50); do hyprctl dispatch 'hl.dsp.window.move({ workspace = "4", follow = false, window = "class:corvid" })' >/dev/null 2>&1; sleep 0.1; done ) &
CORVID_DATA_DIR=$data XDG_CACHE_HOME=$cache RUST_LOG=${RUST_LOG:-info} \
    "$bin" --url="file://$here/blank.html" --smoke-js="$here/smoke-wait.js" --remote-debugging-port=$port >"$data/log" 2>&1 &
pid=$!
for _ in $(seq 60); do curl -sf "http://127.0.0.1:$port/json" | grep -q '"page"' && break; sleep 0.5; done
# wait for the engine (fresh cache: lists are fetched and compiled first)
for _ in $(seq 120); do grep -q "adblock: .*\(engine built\|cached engine loaded\)" "$data/log" && break; sleep 0.5; done
node "$here/cdp-adblock-inject.mjs" $port
kill $pid 2>/dev/null; wait $pid 2>/dev/null || true
grep adblock "$data/log" | sed 's/^/    /' | head -8
echo "cache: $cache/corvid/adblock"
