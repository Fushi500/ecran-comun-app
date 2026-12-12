#!/bin/sh
# Starts Ecran comun at login, user-level (no root): systemd user units bound to the
# graphical session, and the roles in device.toml. Quit stays quit (exit 0); a crash or an
# update (exit 75) starts the role again 5 s later.
#
#   scripts/linux/install-autostart.sh [--host [HOST ARGUMENTS...]] [--station]
#                                      [--update-url URL] [--app] [--start]
#
# Examples:
#   scripts/linux/install-autostart.sh --host --output HDMI-A-2 --station
#   scripts/linux/install-autostart.sh --station --start
#
# --host        the host starts at login; the words after it (up to the next option of
#               this script) are its arguments, as for `ecran-comun host`.
# --station     the station starts at login.
# --update-url  the release URL, written to device.toml, and the update timer
#               (`ecran-comun update apply` 2 min after login, then every 15 min). When
#               ~/.local/bin/ecran-comun is not yet a link into the install layout, this runs
#               `update apply` now (it installs the release when it is newer than the
#               installed build) and links it to
#               ~/.local/share/ecran-comun/current/ecran-comun, so the roles follow updates.
#               It prints the build it replaces and the build it links to.
# --app         also start the menu app (`ecran-comun-app --tray`), if it is installed next
#               to ecran-comun; otherwise this is skipped with a message.
# --start       start the units now too. Without it they are only enabled: they start at the
#               next login.
#
# The program must be installed first as ~/.local/bin/ecran-comun (scripts/linux/
# install-launcher.sh, or the updater's install layout). Run this script again to change the
# roles: it rewrites device.toml and the units. scripts/linux/uninstall-autostart.sh removes
# them. Files: ~/.config/systemd/user/ecran-comun-*.{service,timer} and
# ${XDG_CONFIG_HOME:-~/.config}/ecran-comun/device.toml.
set -eu

usage() {
  sed -n '2,/^set -eu/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
  exit 2
}

host=0 station=0 app=0 start=0 update_url= host_args=
while [ $# -gt 0 ]; do
  case $1 in
    --host)
      host=1
      shift
      while [ $# -gt 0 ]; do
        case $1 in
          --station | --update-url | --update-url=* | --app | --start | --help) break ;;
        esac
        host_args="$host_args$(printf '%s' "$1" | sed 's/[\\"]/\\&/g; s/^/"/; s/$/"/'), "
        shift
      done
      ;;
    --station) station=1; shift ;;
    --update-url)
      [ $# -ge 2 ] || { echo "--update-url needs a URL" >&2; exit 2; }
      update_url=$2; shift 2 ;;
    --update-url=*) update_url=${1#--update-url=}; shift ;;
    --app) app=1; shift ;;
    --start) start=1; shift ;;
    --help | -h) usage ;;
    *) echo "unknown option: $1 (host arguments go after --host)" >&2; usage ;;
  esac
done
[ $host = 1 ] || [ $station = 1 ] || { echo "choose at least one role: --host and/or --station" >&2; usage; }
case $update_url in
  # Plain http only on this machine, as the updater allows: the release machine itself.
  http://*@*) echo "--update-url: no user@ part in an http:// URL" >&2; exit 2 ;;
  '' | https://* | http://127.0.0.1[:/]* | http://localhost[:/]*) ;;
  *) echo "--update-url must start with https:// (http:// only for 127.0.0.1 or localhost)" >&2; exit 2 ;;
esac

bin=$HOME/.local/bin/ecran-comun
[ -x "$bin" ] || { echo "no $bin: install the program first (scripts/linux/install-launcher.sh)" >&2; exit 1; }
units=$HOME/.config/systemd/user
config=${XDG_CONFIG_HOME:-$HOME/.config}/ecran-comun
mkdir -p "$units" "$config"

# device.toml, written whole and renamed into place (a role starting now never reads half).
toml=$config/device.toml
{
  echo "# Written by scripts/linux/install-autostart.sh; read by \`ecran-comun autostart-run\`."
  echo "[autostart]"
  if [ $host = 1 ]; then echo "host = [${host_args%, }]"; fi
  if [ $station = 1 ]; then echo "station = true"; fi
  if [ -n "$update_url" ]; then
    echo
    echo "[update]"
    echo "url = \"$(printf '%s' "$update_url" | sed 's/[\\"]/\\&/g')\""
  fi
} > "$toml.tmp"
mv "$toml.tmp" "$toml"

# Updates: the roles and the timer run ~/.local/bin/ecran-comun, which must point into the
# install layout (`current`), or nothing would follow an update. The first `update apply`
# makes the layout.
has_update=0
if [ -n "$update_url" ] && "$bin" update --help >/dev/null 2>&1; then
  has_update=1
  installed=${XDG_DATA_HOME:-$HOME/.local/share}/ecran-comun/current/ecran-comun
  linked=$(readlink "$bin" || true)
  if [ "$linked" != "$installed" ]; then
    # Not following the install yet: bring the install up to the release first, so an old
    # `current` does not replace a newer binary without a word.
    old_version=$("$bin" --version 2>/dev/null || echo "unknown version")
    echo "--update-url: ecran-comun update apply"
    "$bin" update apply || true
  fi
  if [ -x "$installed" ]; then
    if [ "$linked" != "$installed" ]; then
      if [ -z "$linked" ]; then
        replaced="the program file $bin"
      else
        replaced="$bin (a link to $linked)"
      fi
      echo "--update-url: replacing $replaced: $old_version"
      echo "              with a link to $installed: $("$installed" --version 2>/dev/null || echo "unknown version")"
      ln -sfn "$installed" "$bin.tmp"
      mv -T "$bin.tmp" "$bin"
    fi
  else
    echo "--update-url: no installed build yet; the timer tries every 15 min. Run this script again"
    echo "              after the first update so $bin follows updates."
  fi
elif [ -n "$update_url" ]; then
  echo "--update-url: URL written to device.toml; no update timer, this build has no \`ecran-comun update\`"
fi

# One unit per role: started with the graphical session (uwsm imports WAYLAND_DISPLAY and
# the rest into the user manager), stopped with it, restarted after any exit but 0.
write_unit() { # name description command extra-service-lines
  cat > "$units/$1.service.tmp" <<UNIT
[Unit]
Description=$2
PartOf=graphical-session.target
After=graphical-session.target
StartLimitIntervalSec=0

[Service]
ExecStart=$3
Restart=on-failure
RestartSec=5
$4
[Install]
WantedBy=graphical-session.target
UNIT
  mv "$units/$1.service.tmp" "$units/$1.service"
}

enable=
if [ $host = 1 ]; then
  # Delegate=yes: the host owns its cgroup and lowers its own CPU priority while nobody
  # watches it (as scripts/linux/run-host.sh does for a manual run).
  write_unit ecran-comun-host "Ecran comun host" "%h/.local/bin/ecran-comun autostart-run host" "Delegate=yes
"
  enable="$enable ecran-comun-host.service"
fi
if [ $station = 1 ]; then
  write_unit ecran-comun-station "Ecran comun station" "%h/.local/bin/ecran-comun autostart-run station" ""
  enable="$enable ecran-comun-station.service"
fi

if [ $app = 1 ]; then
  # Next to ecran-comun: the folder of the link's target when ~/.local/bin/ecran-comun is a
  # link into the install layout (it follows updates), else ~/.local/bin.
  target=$(readlink "$bin" || true)
  case $target in
    '') app_bin=$HOME/.local/bin/ecran-comun-app ;;
    /*) app_bin=$(dirname "$target")/ecran-comun-app ;;
    *) app_bin=$HOME/.local/bin/$(dirname "$target")/ecran-comun-app ;;
  esac
  if [ -x "$app_bin" ]; then
    # It waits for the control socket of the host or station itself.
    write_unit ecran-comun-app "Ecran comun menu" "\"$(printf '%s' "$app_bin" | sed 's/[\\"]/\\&/g; s/%/%%/g')\" --tray" ""
    # Ordered after the roles when they start together.
    sed -i 's/^After=graphical-session.target$/After=graphical-session.target ecran-comun-host.service ecran-comun-station.service/' \
      "$units/ecran-comun-app.service"
    enable="$enable ecran-comun-app.service"
  else
    echo "--app: skipped, no menu app at $app_bin"
  fi
fi

if [ $has_update = 1 ]; then
  cat > "$units/ecran-comun-update.service" <<'UNIT'
[Unit]
Description=Ecran comun update

[Service]
Type=oneshot
ExecStart=%h/.local/bin/ecran-comun update apply
UNIT
  cat > "$units/ecran-comun-update.timer" <<'UNIT'
[Unit]
Description=Ecran comun update, 2 min after login and every 15 min

[Timer]
OnStartupSec=2min
OnUnitActiveSec=15min

[Install]
WantedBy=timers.target
UNIT
  enable="$enable ecran-comun-update.timer"
fi

# Entries of an earlier run that this run does not choose: no longer started at login.
for unit in ecran-comun-host.service ecran-comun-station.service ecran-comun-app.service ecran-comun-update.timer; do
  case " $enable " in *" $unit "*) continue ;; esac
  [ -e "$units/$unit" ] || continue
  systemctl --user disable "$unit" 2>/dev/null || true
  rm -f "$units/$unit"
  case $unit in ecran-comun-update.timer) rm -f "$units/ecran-comun-update.service" ;; esac
  echo "removed: $unit (a running one keeps running until it is stopped or the session ends)"
done

systemctl --user daemon-reload
# shellcheck disable=SC2086 # the unit names are plain words
systemctl --user enable $enable
if [ $start = 1 ]; then
  # shellcheck disable=SC2086
  systemctl --user restart $enable
  echo "started:$enable"
else
  echo "enabled:$enable (they start at the next login; --start starts them now)"
fi
echo "roles: $toml"
echo "logs:  journalctl --user -u ecran-comun-host -u ecran-comun-station -f"
