#!/bin/sh
# run.sh starts this supervisor via nohup in a fresh private directory. Keep
# the host lifetime bounded even when the runner can no longer reach the Mac.
set -u
bin=$1
addr=$2
remaining=$3
"$bin" --state-dir host-state host --quality-pattern --no-clipboard --bind "$addr" --pair 60 &
child=$!
echo "$child" >host.pid

while [ "$remaining" -gt 0 ] && [ ! -f host.stop ] && kill -0 "$child" 2>/dev/null; do
    sleep 1
    remaining=$((remaining - 1))
done
if kill "$child" 2>/dev/null; then
    # Give the host time to close its sockets and flush the encoder.
    grace=10
    while [ "$grace" -gt 0 ] && kill -0 "$child" 2>/dev/null; do
        sleep 0.3
        grace=$((grace - 1))
    done
    if [ "$grace" -eq 0 ]; then kill -KILL "$child" 2>/dev/null || true; fi
fi
wait "$child" 2>/dev/null || true
: >host.stopped
