#!/bin/bash
# Idle CPU of the whole process tree, interleaved across variants:
#   tests/bench-idle-cpu.sh rounds 'label|binary|ENV=val ...' ...
# Each run: launch (real profile, workspace 4), wait 25 s to settle, then
# count CPU time (utime+stime of every process in the tree) over 60 s idle
# on the Friends page. Reports CPU ms per minute.
set -u
here=$(cd "$(dirname "$0")" && pwd)
rounds=$1; shift
hz=$(getconf CLK_TCK)
tree() { echo "$1"; for c in $(pgrep -P "$1"); do tree "$c"; done; }
ticks() { # total utime+stime of the given pids
    local t=0 p f
    for p in "$@"; do
        # fields after "(comm)", which may contain spaces: utime=12, stime=13
        f=$(sed 's/.*) //' "/proc/$p/stat" 2>/dev/null | awk '{print $12 + $13}')
        t=$((t + ${f:-0}))
    done
    echo $t
}
to_ws4() { ( sleep 0.3; for i in $(seq 60); do hyprctl dispatch 'hl.dsp.window.move({ workspace = "4", follow = false, window = "class:corvid" })' >/dev/null 2>&1; sleep 0.1; done ) & }
for r in $(seq "$rounds"); do
    for v in "$@"; do
        IFS='|' read -r label bin envs <<<"$v"
        to_ws4
        env $envs "$bin" --new-instance --smoke-js="$here/smoke-wait-long.js" >/dev/null 2>&1 &
        main=$!
        sleep 25
        a=$(ticks $(tree "$main"))
        sleep 60
        procs=$(tree "$main")
        z=$(ticks $procs)
        echo "round $r  $label  idle CPU $(( (z - a) * 1000 / hz )) ms/min  procs $(wc -w <<<"$procs")"
        kill "$main" 2>/dev/null; wait "$main" 2>/dev/null; sleep 3
    done
done
