#!/bin/bash
# Starts the host at login on macOS: a LaunchAgent in ~/Library/LaunchAgents that runs
# `ecran-comun autostart-run host` from the app bundle, and the host's arguments in
# device.toml. Quit stays quit (exit 0); a crash or an update (exit 75) starts it again
# (at most once every 10 s).
#
#   scripts/macos/install-autostart.sh [--update-url URL] [--app] [--start] [host arguments...]
#
# Example:  scripts/macos/install-autostart.sh --start
#
# --update-url  the release URL, written to device.toml, and the update agent
#               (`ecran-comun update apply` at login and every 15 min), which replaces the
#               bundle in place.
# --app         also start the menu app (`ecran-comun-app --tray`), if the bundle has it next
#               to ecran-comun; otherwise this is skipped with a message.
# --start       start the host now too. Without it the agent starts at the next login. A
#               host still running from a manual run-host.sh is left running (stop it with
#               stop-host.sh, then run-host.sh starts the agent).
# Everything else (or everything after `--`) goes to the host, as for `ecran-comun host`.
#
# Needs the signed bundle at ~/ecran-comun/Ecran comun.app (build-bundle.sh) and its
# permissions (README.md). Logs: ~/ecran-comun/logs/host.out.log and host.err.log.
# scripts/macos/run-host.sh and stop-host.sh start and stop the installed agent and leave
# it installed; scripts/macos/uninstall-autostart.sh removes it. Run this script again to
# change the arguments.
set -euo pipefail

LABEL="app.ecrancomun.host"
UPDATE_LABEL="app.ecrancomun.update"
APP_LABEL="app.ecrancomun.app"
BUNDLE="$HOME/ecran-comun/Ecran comun.app"
BIN="$BUNDLE/Contents/MacOS/ecran-comun"
APP_BIN="$BUNDLE/Contents/MacOS/ecran-comun-app"
AGENTS="$HOME/Library/LaunchAgents"
CONFIG="$HOME/Library/Application Support/ecran-comun"
LOGS="$HOME/ecran-comun/logs"
DOMAIN="gui/$(id -u)"

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
  exit 2
}

update_url="" app=0 start=0
while (($#)); do
  case "$1" in
    --update-url)
      (($# >= 2)) || { echo "--update-url needs a URL" >&2; exit 2; }
      update_url="$2"
      shift 2
      ;;
    --update-url=*) update_url="${1#--update-url=}"; shift ;;
    --app) app=1; shift ;;
    --start) start=1; shift ;;
    --help | -h) usage ;;
    --) shift; break ;;
    *) break ;;
  esac
done
case "$update_url" in
  "" | https://*) ;;
  *) echo "--update-url must start with https://" >&2; exit 2 ;;
esac

[[ -x "$BIN" ]] || { echo "no app bundle: run scripts/macos/build-bundle.sh first" >&2; exit 1; }

xml() { printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }
toml() { printf '"%s"' "$(printf '%s' "$1" | sed 's/[\\"]/\\&/g')"; }

mkdir -p "$AGENTS" "$CONFIG" "$LOGS"

# device.toml, written whole and renamed into place.
host_line="host = ["
first=1
for arg in "$@"; do
  if ((first)); then first=0; else host_line+=", "; fi
  host_line+="$(toml "$arg")"
done
host_line+="]"
{
  echo "# Written by scripts/macos/install-autostart.sh; read by \`ecran-comun autostart-run\`."
  echo "[autostart]"
  echo "$host_line"
  if [[ -n "$update_url" ]]; then
    echo
    echo "[update]"
    echo "url = $(toml "$update_url")"
  fi
} >"$CONFIG/device.toml.tmp"
mv "$CONFIG/device.toml.tmp" "$CONFIG/device.toml"

# write_agent LABEL LOG-NAME EXTRA-KEYS PROGRAM [ARGUMENTS...]
write_agent() {
  local label="$1" log="$2" keys="$3" plist="$AGENTS/$1.plist"
  shift 3
  {
    cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>$label</string>
	<key>AssociatedBundleIdentifiers</key>
	<array>
		<string>app.ecrancomun</string>
	</array>
	<key>ProgramArguments</key>
	<array>
PLIST
    local arg
    for arg in "$@"; do printf '\t\t<string>%s</string>\n' "$(xml "$arg")"; done
    cat <<PLIST
	</array>
$keys
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>StandardOutPath</key>
	<string>$(xml "$LOGS/$log.out.log")</string>
	<key>StandardErrorPath</key>
	<string>$(xml "$LOGS/$log.err.log")</string>
</dict>
</plist>
PLIST
  } >"$plist.tmp"
  plutil -lint "$plist.tmp" >/dev/null
  mv "$plist.tmp" "$plist"
  echo "--- wrote $plist"
}

# Started at login and after any exit but 0.
ROLE_KEYS='	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>10</integer>
	<key>ProcessType</key>
	<string>Interactive</string>'

loaded() { launchctl print "$DOMAIN/$1" >/dev/null 2>&1; }

# Removes an agent this run does not choose (an earlier run may have installed it).
drop_agent() {
  if [[ -e "$AGENTS/$1.plist" ]]; then
    if loaded "$1"; then launchctl bootout "$DOMAIN/$1" || true; fi
    rm "$AGENTS/$1.plist"
    echo "--- removed $AGENTS/$1.plist"
  fi
}

write_agent "$LABEL" host "$ROLE_KEYS" "$BIN" autostart-run host
installed=("$LABEL")

if ((app)); then
  if [[ -x "$APP_BIN" ]]; then
    write_agent "$APP_LABEL" app "$ROLE_KEYS" "$APP_BIN" --tray
    installed+=("$APP_LABEL")
  else
    echo "--- --app: skipped, no menu app at $APP_BIN"
  fi
else
  drop_agent "$APP_LABEL"
fi

update_installed=0
if [[ -n "$update_url" ]] && "$BIN" update --help >/dev/null 2>&1; then
  write_agent "$UPDATE_LABEL" update '	<key>RunAtLoad</key>
	<true/>
	<key>StartInterval</key>
	<integer>900</integer>
	<key>ProcessType</key>
	<string>Background</string>' "$BIN" update apply
  installed+=("$UPDATE_LABEL")
  update_installed=1
else
  if [[ -n "$update_url" ]]; then
    echo "--- --update-url: URL written to device.toml; no update agent, this build has no \`ecran-comun update\`"
  fi
  drop_agent "$UPDATE_LABEL"
fi

if ((start)); then
  for label in "${installed[@]}"; do
    if info="$(launchctl print "$DOMAIN/$label" 2>/dev/null)"; then
      # The plist launchd loaded the label from: this agent, or a manual run (run-host.sh).
      from="$(sed -n 's/^[[:space:]]*path = //p' <<<"$info" | sed -n 1p)"
      if [[ "$from" != "$AGENTS/$label.plist" ]] && grep -Eq '^[[:space:]]*state = running$' <<<"$info"; then
        # A host started by hand keeps running; the label can be loaded only once.
        echo "--- $label is running from a manual run (${from:-unknown plist}): left running."
        echo "---   Stop it with scripts/macos/stop-host.sh, then scripts/macos/run-host.sh starts the autostart agent."
        continue
      fi
      # An earlier install of this agent, or a manual run that already ended: reloaded.
      launchctl bootout "$DOMAIN/$label"
      for _ in $(seq 1 50); do
        loaded "$label" || break
        sleep 0.1
      done
    fi
    launchctl bootstrap "$DOMAIN" "$AGENTS/$label.plist"
    echo "--- started $label"
  done
else
  echo "--- installed: starts at the next login (--start starts it now)"
fi
echo "--- roles: $CONFIG/device.toml"
echo "--- logs: $LOGS/host.out.log and $LOGS/host.err.log"
if ((update_installed)); then echo "--- update agent: every 15 min, log $LOGS/update.out.log"; fi
