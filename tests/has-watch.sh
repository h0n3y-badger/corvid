#!/bin/bash
# Theme :has() rewriting: same look as the original CSS, and what it saves.
#   tests/has-watch.sh [binary]   (GUI on workspace 4; scratch data dir)
set -eu
bin=$(readlink -f "${1:-target/release/corvid}")
here=$(cd "$(dirname "$0")" && pwd)
data=$(mktemp -d)
cache=$(mktemp -d)
( sleep 0.2; for i in $(seq 30); do hyprctl dispatch 'hl.dsp.window.move({ workspace = "4", follow = false, window = "class:corvid" })' >/dev/null 2>&1; sleep 0.1; done
  hyprctl dispatch 'hl.dsp.window.set_prop({ prop = "render_unfocused", value = "1", window = "class:corvid" })' >/dev/null 2>&1
  for w in 5 4; do hyprctl dispatch "hl.dsp.window.move({ workspace = \"$w\", follow = false, window = \"class:corvid\" })" >/dev/null 2>&1; sleep 0.3; done ) &
CORVID_JS_DIR=${CORVID_JS_DIR-$here/../js} CORVID_DATA_DIR=$data XDG_CACHE_HOME=$cache timeout 90 "$bin" --new-instance --url="file://$here/blank.html" --smoke-js="$here/smoke-has-watch.js" 2>&1 | grep -o 'SMOKE.*' | tee "$data/out"
wait
grep -q '"pass": *true\|\\"pass\\":true' "$data/out"
