#!/usr/bin/env bash
# Exercise every host/station direction without contacting a Mac, using a GPU
# or reading the installed host's state. All addresses and log lines are fixtures.
set -euo pipefail
umask 077
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export PATH="$tmp:$PATH" EC_QUALITY_MAC_SSH=fixture EC_QUALITY_MAC_ADDR=192.168.1.20
export EC_QUALITY_LINUX_ADDR=10.0.0.7 EC_QUALITY_PORT=47950
export EC_QUALITY_MAC_BIN="$tmp/Ecran comun.app" EC_QUALITY_BIN="$tmp/cli"
export EC_TRACE="$tmp/trace" XDG_RUNTIME_DIR="$tmp/installed"
mkdir "$XDG_RUNTIME_DIR"
echo sentinel >"$XDG_RUNTIME_DIR/host-control.sock"

cat > "$tmp/ssh" <<'STUB'
#!/usr/bin/env bash
set -eu
[[ $1 == -o && $2 == BatchMode=yes && $3 == -o && $4 == ConnectTimeout=* && $5 == fixture ]]
[[ $6 != *"012345"* ]]
if [[ $6 == "mktemp -d /tmp/ec-quality-run.XXXXXX" ]]; then
    if [[ $EC_CASE == ssh ]]; then echo "Permission denied SECRET" >&2; exit 255; fi
    dir=$(mktemp -d /tmp/ec-quality-run.XXXXXX)
    echo "$dir" >> "$EC_TRACE"
    echo "$dir"
    exit
fi
cmd=$6
if [[ $EC_CASE == stop ]]; then
    # Lose both stop attempts, but keep SSH available for a mistaken rm.
    if [[ $cmd == *': >host.stop'* ]]; then echo "SSH failed SECRET" >&2; exit 255; fi
    # Exercise the real watchdog with a two-second deadline in this fixture.
    cmd=${cmd/' 120 <'/' 2 <'}
elif [[ $EC_CASE == stop-retry && $cmd == *': >host.stop'* && ! -f $EC_TRACE.attempt ]]; then
    : > "$EC_TRACE.attempt"
    exit 255
fi
if [[ $cmd == 'rm -rf '* ]]; then
    dir=$(head -n 1 "$EC_TRACE")
    if [[ -f $dir/host.pid && ! -f $dir/host.stopped ]]; then
        : > "$EC_TRACE.early-delete"
    fi
fi
exec bash -c "$cmd"
STUB
cat > "$tmp/scp" <<'STUB'
#!/usr/bin/env bash
set -eu
[[ $1 == -q && $2 == -B && $3 == -o && $4 == ConnectTimeout=* && $5 == fixture:* ]]
if [[ $EC_CASE == collect ]]; then echo "Permission denied SECRET" >&2; exit 1; fi
cp "${5#fixture:}" "$6"
STUB
cat > "$tmp/cli" <<'STUB'
#!/usr/bin/env bash
set -eu
if [[ $1 == dev ]]; then
    [[ $2 == quality-compare && -s $4 && -s $6 && $8 == "$EC_FPS" ]]
    if [[ $EC_CASE == compare ]]; then echo "No such file or directory SECRET" >&2; exit 1; fi
    echo score
    exit
fi
[[ $1 == --state-dir && $XDG_RUNTIME_DIR == /tmp/ec-quality-* ]]
mkdir -p "$2"
state=$(cd "$2" && pwd)
[[ $state == "$XDG_RUNTIME_DIR/"* ]]
echo "$XDG_RUNTIME_DIR" >> "$EC_TRACE"
shift 2
case $1 in
    host)
        [[ $* == "host --quality-pattern --no-clipboard --bind $EC_ADDR --pair 60" ]]
        if [[ $EC_CASE == host ]]; then
            echo "Address already in use at SECRET"; exit 1
        fi
        echo "host listening addr=$EC_ADDR SECRET"
        echo 'Pairing PIN saved to SECRET'
        echo 012345 > "$state/pairing-pin"
        if [[ $EC_CASE == stop ]]; then trap '' TERM; fi
        exec sleep 45
        ;;
    pair)
        [[ $* == "pair $EC_ADDR --pin 012345" ]]
        if [[ $EC_CASE == pair ]]; then
            if [[ $0 == "$EC_QUALITY_MAC_BIN" ]]; then
                echo "Couldn’t reach $EC_ADDR over UDP. SECRET 012345"
            else
                echo "timed out: connect SECRET 012345 $EC_ADDR"
            fi
            exit 1
        fi
        echo "Paired with SECRET at $EC_ADDR"
        ;;
    dev)
        [[ $* == "dev test-client $EC_ADDR --seconds 26 --dump "* && $* == *"--max-fps $EC_FPS --max-kbps 8000" ]]
        if [[ $EC_CASE == stream ]]; then
            echo "Couldn’t reach $EC_ADDR over UDP. SECRET 012345"; exit 1
        fi
        echo stream >"$7"
        echo frames >"$9"
        echo "loss_relay OK"
        ;;
esac
STUB
chmod +x "$tmp"/{ssh,scp,cli}
ln -s "$tmp/cli" "$EC_QUALITY_MAC_BIN"

run() {
    export EC_CASE=$3 EC_QUALITY_OUT="$tmp/$1-$2-$3" EC_ADDR="$4:47950" EC_FPS=$5
    : > "$EC_TRACE"
    local status=0
    "$here/run.sh" "$1" "$2" --max-kbps 8000 >"$tmp/stdout" 2>"$tmp/stderr" || status=$?
    [[ $(cat "$XDG_RUNTIME_DIR/host-control.sock") == sentinel ]]
    [[ ! -f $EC_TRACE.early-delete ]]
    if [[ $EC_CASE == stop ]]; then
        local dir
        dir=$(head -n 1 "$EC_TRACE")
        [[ $dir == /tmp/ec-quality-run.* && -s $dir/host.pid && -d $dir/host-state ]]
        for _ in {1..70}; do
            [[ ! -f $dir/host.stopped ]] || break
            sleep 0.1
        done
        [[ -f $dir/host.stopped ]]
        if kill -0 "$(cat "$dir/host.pid")" 2>/dev/null; then
            echo "Supervisor acknowledged a running host" >&2; exit 1
        fi
        rm -rf -- "$dir"
    fi
    while IFS= read -r dir; do [[ ! -e $dir ]]; done < "$EC_TRACE"
    if [[ $EC_CASE == ok ]]; then
        [[ $status == 0 && $(cat "$EC_QUALITY_OUT/metrics.txt") == score ]]
        for log in host pair client; do [[ -s $EC_QUALITY_OUT/$log.log ]]; done
    else
        local diagnostic=$EC_QUALITY_OUT/diagnostic.txt
        [[ $status != 0 && -s $diagnostic ]]
        grep -q "host=$1 station=$2 stage=${EC_CASE%-retry}" "$diagnostic"
        if grep -rqE 'SECRET|012345|192\.168\.|10\.0\.0\.' "$tmp/stdout" "$tmp/stderr" "$EC_QUALITY_OUT"; then
            echo "Private data escaped the scratch directory" >&2; exit 1
        fi
    fi
}
for spec in 'linux linux 127.0.0.1 60' 'mac linux 192.168.1.20 144' 'mac mac 127.0.0.1 144' 'linux mac 10.0.0.7 60'; do
    read -r host station address fps <<< "$spec"
    run "$host" "$station" ok "$address" "$fps"
    run "$host" "$station" pair "$address" "$fps"
    grep -q 'Host listener started' "$EC_QUALITY_OUT/diagnostic.txt"
    grep -q 'Connection timed out before the PIN exchange' "$EC_QUALITY_OUT/diagnostic.txt"
    run "$host" "$station" stream "$address" "$fps"
    grep -q 'Pairing completed' "$EC_QUALITY_OUT/diagnostic.txt"
    grep -q 'streaming connection timed out after pairing' "$EC_QUALITY_OUT/diagnostic.txt"
    if grep -q 'before the PIN exchange' "$EC_QUALITY_OUT/diagnostic.txt"; then exit 1; fi
done
run mac linux stop 192.168.1.20 144
grep -q 'Could not confirm Mac host shutdown' "$EC_QUALITY_OUT/diagnostic.txt"
run mac mac stop-retry 127.0.0.1 144
[[ -f $EC_TRACE.attempt ]]
if grep -q 'Could not confirm Mac host shutdown' "$EC_QUALITY_OUT/diagnostic.txt"; then exit 1; fi
run mac linux ssh 192.168.1.20 144
grep -q 'Permission denied' "$EC_QUALITY_OUT/diagnostic.txt"
run linux mac host 10.0.0.7 60
grep -q 'host port is already in use' "$EC_QUALITY_OUT/diagnostic.txt"
run mac mac collect 127.0.0.1 144
grep -q 'Permission denied' "$EC_QUALITY_OUT/diagnostic.txt"
run mac linux compare 192.168.1.20 144
grep -q 'required file or program was unavailable' "$EC_QUALITY_OUT/diagnostic.txt"
for address in '' 0.0.0.0 '[::]'; do
    if EC_QUALITY_LINUX_ADDR=$address "$here/run.sh" linux mac >/dev/null 2>&1 ||
        EC_QUALITY_MAC_ADDR=$address "$here/run.sh" mac linux >/dev/null 2>&1; then
        echo "Accepted a missing or wildcard remote host address" >&2; exit 1
    fi
done
echo "Quality harness passed all four directions, failure diagnostics and isolation checks"
