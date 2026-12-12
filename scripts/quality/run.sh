#!/usr/bin/env bash
# Picture-quality pattern run: a host serves the fixed test pattern through its real
# encoder, the test client receives it (with 1 s of 5% packet loss near the end), and
# `dev quality-compare` scores every decoded frame against the RGB pattern (here).
#
#   scripts/quality/run.sh <host> <station> [test-client options...]
#
# linux linux  VA-API, loopback on this machine
# mac mac      VideoToolbox, loopback on a Mac over SSH
# mac linux    set EC_QUALITY_MAC_ADDR to the Mac host's Tailscale address
# linux mac    set EC_QUALITY_LINUX_ADDR to this Linux host's Tailscale address
#
# Any Mac role requires EC_QUALITY_MAC_SSH (noninteractive SSH destination)
# and EC_QUALITY_MAC_BIN (full path to ecran-comun inside the app on the Mac).
# For a cross-machine test the host must accept incoming UDP connections.
# Use an IPv4 address or a bracketed IPv6 address, without the port.
#
# Extra options go to the test client, e.g. `--max-kbps 8000` to cap the bitrate.
# EC_QUALITY_BIN  this machine's ecran-comun (default: target/release/ecran-comun)
# EC_QUALITY_OUT  output directory (use a fresh directory for each run)
# EC_QUALITY_PORT host port (default 47960)
# On failure, diagnostic.txt records the failed stage and observed events.
# A Mac host stops after two minutes if the runner loses its SSH connection.
# Keep full logs from successful runs private. They may contain device details.
set -euo pipefail
umask 077

usage() { sed -n '2,/^set -euo/{ /^#/p; }' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
[[ $# -ge 2 ]] || usage
host_kind=$1 station=$2
shift 2
case $host_kind/$station in
    linux/linux | mac/mac) host_ip=127.0.0.1 ;;
    mac/linux) host_ip=${EC_QUALITY_MAC_ADDR:?set EC_QUALITY_MAC_ADDR} ;;
    linux/mac) host_ip=${EC_QUALITY_LINUX_ADDR:?set EC_QUALITY_LINUX_ADDR} ;;
    *) usage ;;
esac
port=${EC_QUALITY_PORT:-47960}
[[ $port =~ ^[0-9]{1,5}$ ]] && (( 10#$port >= 1 && 10#$port <= 65535 )) || usage
# Never turn an omitted or unspecified cross-machine address into a wildcard bind.
[[ $host_ip =~ ^([0-9.]+|\[[0-9a-fA-F:]+\])$ && $host_ip != 0.0.0.0 && ! $host_ip =~ ^\[[0:]+\]$ ]] || usage
addr=$host_ip:$port

repo=$(cd "$(dirname "$0")/../.." && pwd)
bin=${EC_QUALITY_BIN:-$repo/target/release/ecran-comun}
[[ -x $bin ]] || { echo "no ecran-comun at $bin (build it with cargo build --release -p ecran-comun)" >&2; exit 1; }
out=${EC_QUALITY_OUT:-$(mktemp -d /tmp/ec-quality.XXXXXX)}
mkdir -p "$out"

# The client drops 5% of packets for one second after the second scroll begins.
seconds=26
loss=5
case $host_kind in
    mac) host_fps=144 ;;
    *) host_fps=60 ;;
esac

# A separate runtime directory keeps the test host off the installed host's
# control socket. Only the two scratch folders ever hold keys and pairing PINs.
work=$(mktemp -d /tmp/ec-quality-local.XXXXXX)
export XDG_RUNTIME_DIR="$work"
host_pid=
mac_host_started=0
remote=
stage=setup
mac_ssh() {
    ssh -o BatchMode=yes -o ConnectTimeout=10 "$EC_QUALITY_MAC_SSH" "$1" 2>>"$work/ssh.log"
}
mac_run() {
    mac_ssh "cd '$remote' && export XDG_RUNTIME_DIR='$remote' PATH=\"\$PATH:/opt/homebrew/bin:/usr/local/bin\" && {
$1
}"
}

# Reduce even an unrecognized or remote error to a fixed vocabulary. Never
# print raw logs: a line can contain a peer name, address, fingerprint or PIN.
diagnose() {
    printf 'host=%s station=%s stage=%s\n' "$host_kind" "$station" "$stage"
    {
        cat "$work"/*.log 2>/dev/null || true
        if [[ -n $remote ]]; then
            mac_run 'cat host.log pair.log client.log 2>/dev/null' || true
        fi
    } | awk -v stage="$stage" '
        /host listening/           { listening=1 }
        /Pairing PIN saved/        { window=1 }
        /event=Paired|Paired with/ { paired=1 }
        /event=ClientConnected/    { connected=1 }
        /event=PairingFailed/      { refused=1 }
        /timed out: connect|reach .* over UDP/ { timeout=1 }
        /[Aa]ddress already in use/ { busy=1 }
        /no host-control.sock/     { control=1 }
        /[Pp]ermission denied/     { denied=1 }
        /[Nn]o such file or directory|command not found/ { missing=1 }
        END {
            if (listening) print "Host listener started."
            if (window) print "Pairing window opened."
            if (paired) print "Pairing completed."
            if (connected) print "Streaming client connected."
            if (refused) print "Host reported a failed pairing."
            if (timeout && stage == "pair" && !paired) print "Connection timed out before the PIN exchange. Check the host address, route and incoming UDP permissions."
            else if (timeout && stage == "stream") print "The streaming connection timed out after pairing."
            else if (timeout) print "A connection timed out."
            if (busy) print "The host port is already in use."
            if (control) print "Host control socket unavailable."
            if (denied) print "Permission denied."
            if (missing) print "A required file or program was unavailable."
        }'
}

stop_host() {
    if [[ -n $host_pid ]]; then
        kill "$host_pid" 2>/dev/null || true
        wait "$host_pid" 2>/dev/null || true
        host_pid=
    fi
    if (( mac_host_started )); then
        # Only the supervisor can confirm that its child has exited. A failed
        # SSH call leaves the flag set so the exit trap can retry safely.
        mac_run '
            : >host.stop || exit 1
            attempts=0
            while [ "$attempts" -lt 80 ]; do
                if [ -f host.stopped ]; then exit 0; fi
                attempts=$((attempts+1))
                sleep 0.1
            done
            exit 1' || return 1
        mac_host_started=0
    fi
}

finish() {
    local rc=$?
    set +e
    if (( rc != 0 )); then
        diagnose >"$out/diagnostic.txt"
        cat "$out/diagnostic.txt" >&2
        echo "Quality run failed. See $out/diagnostic.txt" >&2
    fi
    if ! stop_host; then
        echo "Could not confirm Mac host shutdown. The Mac test directory was retained." | tee -a "$out/diagnostic.txt" >&2
        echo "Retained on the Mac: $remote" >&2
        if (( rc == 0 )); then rc=1; fi
    elif [[ -n $remote ]]; then
        mac_ssh "rm -rf '$remote'" || echo "Could not remove the temporary Mac test directory." >&2
    fi
    rm -rf -- "$work"
    exit "$rc"
}
trap finish EXIT
trap 'exit 130' INT TERM

if [[ $host_kind == mac || $station == mac ]]; then
    : "${EC_QUALITY_MAC_SSH:?set EC_QUALITY_MAC_SSH}" "${EC_QUALITY_MAC_BIN:?set EC_QUALITY_MAC_BIN}"
    stage=ssh
    path=$(mac_ssh "mktemp -d /tmp/ec-quality-run.XXXXXX")
    [[ $path =~ ^/tmp/ec-quality-run\.[a-zA-Z0-9]{6}$ ]] || exit 1
    remote=$path
    printf -v mac_bin '%q' "$EC_QUALITY_MAC_BIN"
fi

stage=host
if [[ $host_kind == mac ]]; then
    mac_host_started=1
    mac_run "cat >host.sh || exit 1
nohup /bin/sh host.sh $mac_bin '$addr' 120 </dev/null >host.log 2>&1 &" <"$repo/scripts/quality/mac-host.sh"
else
    "$bin" --state-dir "$work/host-state" host --quality-pattern --no-clipboard --bind "$addr" --pair 60 \
        >"$work/host.log" 2>&1 &
    host_pid=$!
fi

wait_for_pin() {
    local pin
    if [[ $host_kind == mac ]]; then
        # A single SSH connection bounds startup polling even on a slow link.
        pin=$(mac_run '
            attempts=0
            while [ "$attempts" -lt 100 ]; do
                if [ -f host.stopped ]; then exit 1; fi
                if [ -s host-state/pairing-pin ]; then cat host-state/pairing-pin; exit; fi
                attempts=$((attempts+1))
                sleep 0.1
            done
            exit 1') || return 1
        [[ $pin =~ ^[0-9]{6}$ ]] || return 1
        echo "$pin"
        return
    fi
    for _ in {1..100}; do
        kill -0 "$host_pid" 2>/dev/null || return 1
        pin=$(cat "$work/host-state/pairing-pin" 2>/dev/null || true)
        if [[ $pin =~ ^[0-9]{6}$ ]]; then
            echo "$pin"
            return 0
        fi
        sleep 0.1
    done
    return 1
}
pin=$(wait_for_pin)

stage=pair
if [[ $station == mac ]]; then
    # Keep the PIN out of the SSH command line and remote shell history.
    printf '%s\n' "$pin" | mac_run "read -r pin && $mac_bin --state-dir client-state pair '$addr' --pin \"\$pin\" >pair.log 2>&1"
    stage=stream
    extra=
    if [[ $# -gt 0 ]]; then extra=$(printf ' %q' "$@"); fi
    mac_run "$mac_bin --state-dir client-state dev test-client '$addr' --seconds $seconds --dump stream.hevc --frame-log frames.log --loss $loss --max-fps $host_fps$extra >client.log 2>&1"
else
    "$bin" --state-dir "$work/client-state" pair "$addr" --pin "$pin" >"$work/pair.log" 2>&1
    stage=stream
    "$bin" --state-dir "$work/client-state" dev test-client "$addr" --seconds "$seconds" \
        --dump "$out/stream.hevc" --frame-log "$out/frames.log" --loss "$loss" --max-fps "$host_fps" "$@" >"$work/client.log" 2>&1
fi

stage=stop
stop_host
stage=collect
if [[ $station == mac ]]; then
    for file in stream.hevc frames.log; do
        scp -q -B -o ConnectTimeout=10 "$EC_QUALITY_MAC_SSH:$remote/$file" "$out/" 2>>"$work/ssh.log"
    done
    mac_run 'cat pair.log' >"$work/pair.log"
    mac_run 'cat client.log' >"$work/client.log"
fi
if [[ $host_kind == mac ]]; then
    mac_run 'cat host.log' >"$work/host.log"
fi

stage=compare
echo "quality run: host=$host_kind station=$station options=${*:-default} files=$out"
"$bin" dev quality-compare --dump "$out/stream.hevc" --frame-log "$out/frames.log" \
    --host-fps "$host_fps" --frames-csv "$out/scored.csv" --export-dir "$out" 2>"$work/compare.log" | tee "$out/metrics.txt"
cp "$work"/{host,pair,client}.log "$out/"
echo "host_bitrate_changes $(grep -cE 'bitrate changed|encoder bitrate now' "$out/host.log" || true)  (Linux: each one reopens the encoder with a keyframe)"
grep '^loss_relay' "$out/client.log" || true
