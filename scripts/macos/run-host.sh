#!/bin/bash
# Starts the host through the LaunchAgent and leaves it running until it is stopped.
#
#   scripts/macos/run-host.sh [--seconds N] [host arguments...]
#
# Example:  scripts/macos/run-host.sh --pair 120
#
# By default the script starts the agent and exits: the host keeps running until you stop
# it with scripts/macos/stop-host.sh, quit it some other way, or the Mac shuts down or
# logs out. There is no time limit. If the host is already running the script says so and
# exits 0 without touching it (the host arguments are then ignored; stop it first to
# start it with other ones). An agent that is loaded but not running (the host exited on
# its own) is booted out and started again with the new arguments.
#
# --seconds N is a test option, off by default: the script stays in the foreground, shows
# the host's log for N seconds, then boots the agent out again (also on Ctrl+C).
#
# The agent's output goes to log files, so the pairing PIN is not printed there: the host
# writes it to the private file `pairing-pin` in its state dir (removed when the pairing
# window closes). With `--pair` among the arguments this script prints the PIN from there
# only when its own output is a terminal; otherwise (a pipe, a file, a captured session)
# it prints where the file is and leaves the PIN in it (a `--state-dir DIR` argument moves
# the file).
#
# With autostart installed (scripts/macos/install-autostart.sh, the agent's plist in
# ~/Library/LaunchAgents) the script starts that agent: the host takes its arguments from
# device.toml, so arguments given here are ignored, and --seconds is refused. It never
# removes that plist.
#
# Without autostart it copies the LaunchAgent plist to ~/ecran-comun/launchd (adding the
# host arguments), bootstraps it from there and starts it. The copy is not in
# ~/Library/LaunchAgents, so launchd does not load it at login with stale arguments. That
# agent has no RunAtLoad and no KeepAlive, so it never starts at login and does not come
# back after it ends. Run it at the Mac (macOS capture and input need the login session),
# after build-bundle.sh and the one-time permissions in README.md.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STATE_DIR="$HOME/Library/Application Support/ecran-comun"
PAIR=0
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do
  case "${args[i]}" in
    --state-dir) STATE_DIR="${args[i + 1]:-$STATE_DIR}" ;;
    --state-dir=*) STATE_DIR="${args[i]#--state-dir=}" ;;
    --pair | --pair=*) PAIR=1 ;;
  esac
done
PIN_FILE="$STATE_DIR/pairing-pin"
LABEL="app.ecrancomun.host"
PLIST="$HOME/ecran-comun/launchd/$LABEL.plist"
AUTOSTART_PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LOGS="$HOME/ecran-comun/logs"
DOMAIN="gui/$(id -u)"
SECONDS_TO_RUN=""
BOOTSTRAPPED=0

if [[ "${1:-}" == "--seconds" ]]; then
  SECONDS_TO_RUN="${2:-}"
  [[ "$SECONDS_TO_RUN" =~ ^[1-9][0-9]*$ ]] || {
    echo "--seconds needs a whole number of seconds, such as 300" >&2
    exit 2
  }
  shift 2
fi

[[ -x "$HOME/ecran-comun/Ecran comun.app/Contents/MacOS/ecran-comun" ]] || {
  echo "no app bundle: run scripts/macos/build-bundle.sh first" >&2
  exit 1
}
# The plist launchd loaded the label from, empty when it is not loaded.
loaded_path() {
  launchctl print "$DOMAIN/$LABEL" 2>/dev/null | sed -n 's/^[[:space:]]*path = //p' | head -n 1
}
wait_unloaded() {
  # bootout can return before the label is gone; bootstrap fails if it is still there.
  for _ in $(seq 1 50); do
    launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 || break
    sleep 0.1
  done
}

if [[ -e "$AUTOSTART_PLIST" ]] && grep -q '<string>autostart-run</string>' "$AUTOSTART_PLIST"; then
  if [[ -n "$SECONDS_TO_RUN" ]]; then
    echo "autostart is installed: --seconds needs a manual run (scripts/macos/uninstall-autostart.sh first)" >&2
    exit 2
  fi
  if (($#)); then
    echo "--- autostart is installed: the host takes its arguments from device.toml in $STATE_DIR; ignored: $*"
  fi
  if LOADED="$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null)"; then
    if grep -Eq '^[[:space:]]*state = running$' <<<"$LOADED"; then
      echo "--- $LABEL is already running: left as it is (stop it with scripts/macos/stop-host.sh)"
      exit 0
    fi
    if [[ "$(loaded_path)" == "$AUTOSTART_PLIST" ]]; then
      launchctl kickstart "$DOMAIN/$LABEL"
      echo "--- $LABEL started (autostart agent; logs: $LOGS/host.out.log and host.err.log)"
      exit 0
    fi
    echo "--- $LABEL is loaded from a manual run but not running: booting it out"
    launchctl bootout "$DOMAIN/$LABEL"
    wait_unloaded
  fi
  mkdir -p "$LOGS"
  # RunAtLoad starts it.
  launchctl bootstrap "$DOMAIN" "$AUTOSTART_PLIST"
  echo "--- $LABEL started (autostart agent; logs: $LOGS/host.out.log and host.err.log)"
  exit 0
fi
if [[ -e "$AUTOSTART_PLIST" ]]; then
  echo "--- note: $AUTOSTART_PLIST is an older copy without autostart; launchd loads it at login" >&2
  echo "---       (scripts/macos/uninstall-autostart.sh removes it)" >&2
fi

# Loaded is not running: only `state = running` means the host is up. Anything else that is
# loaded (the host exited on its own, or launchd loaded an old plist) is booted out first.
if LOADED="$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null)"; then
  if grep -Eq '^[[:space:]]*state = running$' <<<"$LOADED"; then
    echo "--- $LABEL is already running: left as it is (stop it with scripts/macos/stop-host.sh)"
    exit 0
  fi
  echo "--- $LABEL is loaded but not running: booting it out to start it again"
  launchctl bootout "$DOMAIN/$LABEL"
  wait_unloaded
fi

mkdir -p "$(dirname "$PLIST")" "$LOGS"
cp "$HERE/$LABEL.plist" "$PLIST"
# The checked-in sample has no knowledge of the current user's home directory.
plutil -replace ProgramArguments.0 -string "$HOME/ecran-comun/Ecran comun.app/Contents/MacOS/ecran-comun" "$PLIST"
plutil -replace StandardOutPath -string "$LOGS/host.out.log" "$PLIST"
plutil -replace StandardErrorPath -string "$LOGS/host.err.log" "$PLIST"
for arg in "$@"; do
  /usr/libexec/PlistBuddy -c "Add :ProgramArguments: string $arg" "$PLIST"
done
plutil -lint "$PLIST"

# Only the timed test run shows the log in the foreground, and only what it writes itself.
TAIL_PID=""
if [[ -n "$SECONDS_TO_RUN" ]]; then
  : >>"$LOGS/host.out.log"
  : >>"$LOGS/host.err.log"
  tail -n 0 -F "$LOGS/host.out.log" "$LOGS/host.err.log" &
  TAIL_PID=$!

  cleanup() {
    # Only boot out what this run bootstrapped.
    if ((BOOTSTRAPPED)); then launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true; fi
    kill "$TAIL_PID" 2>/dev/null || true
    if ((BOOTSTRAPPED)); then echo "--- stopped $LABEL"; fi
  }
  trap cleanup EXIT
  # INT and TERM must end the script too (a trap alone would run cleanup and keep sleeping);
  # `exit` runs the EXIT trap.
  trap 'exit 130' INT TERM
fi

# A PIN file left by an earlier run must not be mistaken for this run's.
if [[ -e "$PIN_FILE" ]]; then rm "$PIN_FILE"; fi
launchctl bootstrap "$DOMAIN" "$PLIST"
BOOTSTRAPPED=1
launchctl kickstart "$DOMAIN/$LABEL"
if [[ -n "$SECONDS_TO_RUN" ]]; then
  echo "--- $LABEL running for ${SECONDS_TO_RUN}s (test run, Ctrl+C to stop earlier)"
else
  echo "--- $LABEL started and left running (stop it with scripts/macos/stop-host.sh)"
  echo "--- logs: $LOGS/host.out.log and $LOGS/host.err.log"
fi
if ((PAIR)); then
  for _ in $(seq 1 100); do
    [[ -s "$PIN_FILE" ]] && break
    sleep 0.2
  done
  if [[ -s "$PIN_FILE" ]]; then
    if [ -t 1 ]; then
      echo "--- Pairing PIN: $(cat "$PIN_FILE")"
    else
      echo "--- Pairing PIN not printed (output is not a terminal): read it from $PIN_FILE while the pairing window is open"
    fi
  else
    echo "--- no PIN file at $PIN_FILE (pairing window closed, or the host did not start: see the logs)" >&2
  fi
fi
if [[ -n "$SECONDS_TO_RUN" ]]; then
  # In the background with `wait`, so INT and TERM are handled at once, not after the sleep.
  sleep "$SECONDS_TO_RUN" &
  wait $!
fi
